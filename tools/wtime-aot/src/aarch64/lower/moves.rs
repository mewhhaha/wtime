//! Register, spill-slot, and parallel moves.

use super::{LowerA64, SFP1, SFP2, SGP1, SGP2, SGP3};
use crate::aarch64::asm::{A64Asm, Reg, VReg};
use crate::aarch64::regalloc::{A64Loc, A64RematConst};
use crate::x64::ir::{Ty, Val};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum MoveLoc {
    Gp(Reg),
    Fp(VReg),
    Stack(i32),
    Remat(A64RematConst),
    RematAddr {
        base_reg: Reg,
        disp: i32,
        is64: bool,
    },
}

impl From<A64Loc> for MoveLoc {
    fn from(l: A64Loc) -> Self {
        match l {
            A64Loc::Gp(r) => MoveLoc::Gp(r),
            A64Loc::Fp(v) => MoveLoc::Fp(v),
            A64Loc::Spill(off) => MoveLoc::Stack(off),
            A64Loc::Remat(rc) => MoveLoc::Remat(rc),
            A64Loc::RematAddr {
                base_reg,
                disp,
                is64,
                ..
            } => MoveLoc::RematAddr {
                base_reg,
                disp,
                is64,
            },
        }
    }
}

#[inline]
fn move_src_read_loc(src: MoveLoc) -> MoveLoc {
    match src {
        MoveLoc::RematAddr { base_reg, .. } => MoveLoc::Gp(base_reg),
        other => other,
    }
}

/// Emits a load from `[base + off]` supporting arbitrary `off >= 0` using `addr_tmp` if needed.
pub fn emit_load_off(
    asm: &mut A64Asm,
    ty: Ty,
    dst_gp: Option<Reg>,
    dst_fp: Option<VReg>,
    base: Reg,
    off: i32,
    addr_tmp: Reg,
) {
    assert!(off >= 0);
    let uoff = off as u32;
    let (align_mask, max_uimm) = match ty {
        Ty::I32 | Ty::F32 => (3u32, 4095 * 4),
        Ty::I64 | Ty::F64 => (7u32, 4095 * 8),
        Ty::V128 => (15u32, 4095 * 16),
    };
    let (eff_base, eff_off) = if (uoff & align_mask) == 0 && uoff <= max_uimm {
        (base, uoff)
    } else {
        asm.add_i32_checked(true, addr_tmp, base, off, addr_tmp);
        (addr_tmp, 0)
    };
    match ty {
        Ty::I32 => asm.ldr_uimm(false, dst_gp.unwrap(), eff_base, eff_off),
        Ty::I64 => asm.ldr_uimm(true, dst_gp.unwrap(), eff_base, eff_off),
        Ty::F32 => asm.ldr_s_uimm(dst_fp.unwrap(), eff_base, eff_off),
        Ty::F64 => asm.ldr_d_uimm(dst_fp.unwrap(), eff_base, eff_off),
        Ty::V128 => asm.ldr_q_uimm(dst_fp.unwrap(), eff_base, eff_off),
    }
}

/// Emits a store to `[base + off]` supporting arbitrary `off >= 0` using `addr_tmp` if needed.
pub fn emit_store_off(
    asm: &mut A64Asm,
    ty: Ty,
    src_gp: Option<Reg>,
    src_fp: Option<VReg>,
    base: Reg,
    off: i32,
    addr_tmp: Reg,
) {
    assert!(off >= 0);
    let uoff = off as u32;
    let (align_mask, max_uimm) = match ty {
        Ty::I32 | Ty::F32 => (3u32, 4095 * 4),
        Ty::I64 | Ty::F64 => (7u32, 4095 * 8),
        Ty::V128 => (15u32, 4095 * 16),
    };
    let (eff_base, eff_off) = if (uoff & align_mask) == 0 && uoff <= max_uimm {
        (base, uoff)
    } else {
        asm.add_i32_checked(true, addr_tmp, base, off, addr_tmp);
        (addr_tmp, 0)
    };
    match ty {
        Ty::I32 => asm.str_uimm(false, src_gp.unwrap(), eff_base, eff_off),
        Ty::I64 => asm.str_uimm(true, src_gp.unwrap(), eff_base, eff_off),
        Ty::F32 => asm.str_s_uimm(src_fp.unwrap(), eff_base, eff_off),
        Ty::F64 => asm.str_d_uimm(src_fp.unwrap(), eff_base, eff_off),
        Ty::V128 => asm.str_q_uimm(src_fp.unwrap(), eff_base, eff_off),
    }
}

pub(super) fn emit_single_move(asm: &mut A64Asm, dst: MoveLoc, src: MoveLoc, ty: Ty) {
    if dst == src {
        return;
    }
    let is64 = ty == Ty::I64;
    match (dst, src) {
        (MoveLoc::Gp(d), MoveLoc::Gp(s)) => asm.mov_r(is64, d, s),
        (MoveLoc::Gp(d), MoveLoc::Stack(off)) => {
            emit_load_off(asm, ty, Some(d), None, Reg::SP, off, SGP3);
        }
        (MoveLoc::Stack(off), MoveLoc::Gp(s)) => {
            emit_store_off(asm, ty, Some(s), None, Reg::SP, off, SGP3);
        }
        (MoveLoc::Fp(d), MoveLoc::Fp(s)) => {
            if ty == Ty::V128 {
                asm.mov_16b(d, s);
            } else {
                asm.fmov_fp(ty == Ty::F64, d, s);
            }
        }
        (MoveLoc::Fp(d), MoveLoc::Stack(off)) => {
            emit_load_off(asm, ty, None, Some(d), Reg::SP, off, SGP3);
        }
        (MoveLoc::Stack(off), MoveLoc::Fp(s)) => {
            emit_store_off(asm, ty, None, Some(s), Reg::SP, off, SGP3);
        }
        (MoveLoc::Gp(d), MoveLoc::Remat(rc)) => match rc {
            A64RematConst::I32(c) => asm.mov_imm32(d, c as u32),
            A64RematConst::I64(c) => asm.mov_imm64(d, c as u64),
        },
        (MoveLoc::Stack(off), MoveLoc::Remat(rc)) => {
            match rc {
                A64RematConst::I32(c) => asm.mov_imm32(SGP1, c as u32),
                A64RematConst::I64(c) => asm.mov_imm64(SGP1, c as u64),
            }
            emit_store_off(asm, ty, Some(SGP1), None, Reg::SP, off, SGP3);
        }
        (
            MoveLoc::Gp(d),
            MoveLoc::RematAddr {
                base_reg,
                disp,
                is64,
            },
        ) => {
            if disp >= 0 {
                asm.add_imm(is64, d, base_reg, disp as u16);
            } else {
                asm.sub_imm(is64, d, base_reg, disp.unsigned_abs() as u16);
            }
        }
        (
            MoveLoc::Stack(off),
            MoveLoc::RematAddr {
                base_reg,
                disp,
                is64,
            },
        ) => {
            if disp >= 0 {
                asm.add_imm(is64, SGP1, base_reg, disp as u16);
            } else {
                asm.sub_imm(is64, SGP1, base_reg, disp.unsigned_abs() as u16);
            }
            emit_store_off(asm, ty, Some(SGP1), None, Reg::SP, off, SGP3);
        }
        (MoveLoc::Stack(doff), MoveLoc::Stack(soff)) => {
            if ty.is_fp() {
                emit_load_off(asm, ty, None, Some(SFP2), Reg::SP, soff, SGP3);
                emit_store_off(asm, ty, None, Some(SFP2), Reg::SP, doff, SGP3);
            } else {
                emit_load_off(asm, ty, Some(SGP1), None, Reg::SP, soff, SGP3);
                emit_store_off(asm, ty, Some(SGP1), None, Reg::SP, doff, SGP3);
            }
        }
        _ => unreachable!("aarch64 mismatched move: {dst:?} <- {src:?} ({ty:?})"),
    }
}

pub(super) fn emit_parallel_moves(asm: &mut A64Asm, raw_moves: &[(MoveLoc, MoveLoc, Ty)]) {
    let mut moves: Vec<(MoveLoc, MoveLoc, Ty)> = raw_moves
        .iter()
        .copied()
        .filter(|(d, s, _)| d != s)
        .collect();
    let n = moves.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        emit_single_move(asm, moves[0].0, moves[0].1, moves[0].2);
        return;
    }
    let mut active = vec![true; n];
    let mut remaining = n;
    while remaining > 0 {
        let mut progressed = true;
        while progressed {
            progressed = false;
            for i in 0..n {
                if !active[i] {
                    continue;
                }
                let dst = moves[i].0;
                if (0..n).any(|j| j != i && active[j] && move_src_read_loc(moves[j].1) == dst) {
                    continue;
                }
                active[i] = false;
                remaining -= 1;
                emit_single_move(asm, moves[i].0, moves[i].1, moves[i].2);
                progressed = true;
            }
        }
        if remaining == 0 {
            break;
        }
        let k = (0..n).find(|&i| active[i]).unwrap();
        let (_, src0, ty0) = moves[k];
        let tmp = if ty0.is_fp() {
            MoveLoc::Fp(SFP1)
        } else {
            MoveLoc::Gp(SGP2)
        };
        emit_single_move(asm, tmp, src0, ty0);
        moves[k].1 = tmp;
    }
}

impl<'a> LowerA64<'a> {
    #[inline]
    pub(super) fn loc(&self, v: Val) -> A64Loc {
        self.alloc.locs[v.0 as usize]
    }
    #[inline]
    pub(super) fn ty(&self, v: Val) -> Ty {
        self.ir.val_tys[v.0 as usize]
    }

    pub(super) fn gp_read(&mut self, v: Val, scratch: Reg) -> Reg {
        match self.loc(v) {
            A64Loc::Gp(r) => r,
            A64Loc::Spill(off) => {
                let ty = self.ty(v);
                emit_load_off(&mut self.asm, ty, Some(scratch), None, Reg::SP, off, SGP3);
                scratch
            }
            A64Loc::Remat(rc) => {
                match rc {
                    A64RematConst::I32(c) => self.asm.mov_imm32(scratch, c as u32),
                    A64RematConst::I64(c) => self.asm.mov_imm64(scratch, c as u64),
                }
                scratch
            }
            A64Loc::RematAddr {
                base_reg,
                disp,
                is64,
                ..
            } => {
                if disp >= 0 {
                    self.asm.add_imm(is64, scratch, base_reg, disp as u16);
                } else {
                    self.asm
                        .sub_imm(is64, scratch, base_reg, disp.unsigned_abs() as u16);
                }
                scratch
            }
            A64Loc::Fp(_) => unreachable!("aarch64: expected GP val"),
        }
    }

    pub(super) fn gp_write_reg(&self, v: Val) -> Reg {
        match self.loc(v) {
            A64Loc::Gp(r) => r,
            A64Loc::Spill(_) => SGP1,
            A64Loc::Fp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => {
                unreachable!("aarch64: expected GP val")
            }
        }
    }

    pub(super) fn gp_commit(&mut self, v: Val, r: Reg) {
        let ty = self.ty(v);
        match self.loc(v) {
            A64Loc::Gp(d) => {
                if d != r {
                    self.asm.mov_r(ty == Ty::I64, d, r);
                }
            }
            A64Loc::Spill(off) => {
                emit_store_off(&mut self.asm, ty, Some(r), None, Reg::SP, off, SGP3);
            }
            A64Loc::Fp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => unreachable!(),
        }
    }

    pub(super) fn fp_read(&mut self, v: Val, scratch: VReg) -> VReg {
        match self.loc(v) {
            A64Loc::Fp(r) => r,
            A64Loc::Spill(off) => {
                let ty = self.ty(v);
                emit_load_off(&mut self.asm, ty, None, Some(scratch), Reg::SP, off, SGP3);
                scratch
            }
            A64Loc::Gp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => {
                unreachable!("aarch64: expected FP val")
            }
        }
    }

    pub(super) fn fp_write_reg(&self, v: Val) -> VReg {
        match self.loc(v) {
            A64Loc::Fp(r) => r,
            A64Loc::Spill(_) => SFP1,
            A64Loc::Gp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => unreachable!(),
        }
    }

    pub(super) fn fp_commit(&mut self, v: Val, r: VReg) {
        let ty = self.ty(v);
        match self.loc(v) {
            A64Loc::Fp(d) => {
                if d != r {
                    if ty == Ty::V128 {
                        self.asm.mov_16b(d, r);
                    } else {
                        self.asm.fmov_fp(ty == Ty::F64, d, r);
                    }
                }
            }
            A64Loc::Spill(off) => {
                emit_store_off(&mut self.asm, ty, None, Some(r), Reg::SP, off, SGP3);
            }
            A64Loc::Gp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => unreachable!(),
        }
    }
}
