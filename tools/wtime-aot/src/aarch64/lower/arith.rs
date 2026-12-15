//! Instruction dispatch and scalar arithmetic lowering.

use super::moves::{MoveLoc, emit_single_move};
use super::{A64LiveFlags, LowerA64, SFP1, SFP2, SGP1, SGP2, SGP3};
use crate::aarch64::asm::{Cond, Reg, VReg};
use crate::aarch64::regalloc::A64Loc;
use crate::x64::ir::{
    CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, IntBinOp, LoadKind, Op, SimdLaneKind, TruncOp, Ty,
    Val, VecReduceKind,
};
use crate::x64::{TRAP_DIV_ZERO, TRAP_INT_OVERFLOW, TRAP_INVALID_CONV};

fn cmp_to_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Eq => Cond::Eq,
        CmpOp::Ne => Cond::Ne,
        CmpOp::LtS => Cond::Lt,
        CmpOp::LtU => Cond::Lo,
        CmpOp::GtS => Cond::Gt,
        CmpOp::GtU => Cond::Hi,
        CmpOp::LeS => Cond::Le,
        CmpOp::LeU => Cond::Ls,
        CmpOp::GeS => Cond::Ge,
        CmpOp::GeU => Cond::Hs,
    }
}

impl<'a> LowerA64<'a> {
    pub(super) fn is_upper32_zero(&mut self, v: Val) -> bool {
        let table =
            self.val_upper32_zero.get_or_insert_with(|| {
                let mut flags = vec![false; self.ir.val_tys.len()];
                for bb in &self.ir.blocks {
                    for inst in &bb.insts {
                        let Some(res) = inst.res else {
                            continue;
                        };
                        let z = match inst.op {
                            Op::ConstI32(_)
                            | Op::I32Eqz(_)
                            | Op::I64Eqz(_)
                            | Op::I32Clz(_)
                            | Op::I32Ctz(_)
                            | Op::I32Popcnt(_)
                            | Op::I64Clz(_)
                            | Op::I64Ctz(_)
                            | Op::I64Popcnt(_)
                            | Op::I32WrapI64(_)
                            | Op::I64ExtendI32U(_)
                            | Op::I32Extend8S(_)
                            | Op::I32Extend16S(_)
                            | Op::I32Bin(..)
                            | Op::I32BinImm(..)
                            | Op::AddScaled { is64: false, .. }
                            | Op::I32Cmp(..)
                            | Op::I32CmpImm(..)
                            | Op::I64Cmp(..)
                            | Op::I64CmpImm(..)
                            | Op::F32Cmp(..)
                            | Op::F64Cmp(..)
                            | Op::I32ReinterpretF32(_)
                            | Op::MemByteSum { .. }
                            | Op::VecReduceLoop {
                                kind:
                                    VecReduceKind::I32Sum
                                    | VecReduceKind::I32Xor
                                    | VecReduceKind::I32Dot,
                                ..
                            }
                            | Op::SimdOuterLoop { .. }
                            | Op::V128ToI32 { .. }
                            | Op::Avx2ByteMask32 { .. } => true,
                            Op::ConstI64(c) => (c as u64) <= u32::MAX as u64,
                            Op::I64BinImm(IntBinOp::ShrU, _, imm) => (imm & 63) >= 32,
                            Op::I64BinImm(IntBinOp::And, _, imm) => imm >= 0,
                            Op::Load { kind, .. } | Op::LoadScaled { kind, .. } => matches!(
                                kind,
                                LoadKind::I32
                                    | LoadKind::I32Load8S
                                    | LoadKind::I32Load8U
                                    | LoadKind::I32Load16S
                                    | LoadKind::I32Load16U
                                    | LoadKind::I64Load8U
                                    | LoadKind::I64Load16U
                                    | LoadKind::I64Load32U
                            ),
                            Op::V128ExtractLane { kind, .. } => matches!(
                                kind,
                                SimdLaneKind::I8x16S
                                    | SimdLaneKind::I8x16U
                                    | SimdLaneKind::I16x8S
                                    | SimdLaneKind::I16x8U
                                    | SimdLaneKind::I32x4
                            ),
                            _ => false,
                        };
                        if z {
                            flags[res.0 as usize] = true;
                        }
                    }
                }
                flags
            });
        table.get(v.0 as usize).copied().unwrap_or(false)
    }

    pub(super) fn emit_int_cmp_flags_reusing(
        &mut self,
        prev_flags: Option<A64LiveFlags>,
        kind: CmpBranchKind,
        a: Val,
        b: Val,
    ) -> (Cond, Option<A64LiveFlags>) {
        match kind {
            CmpBranchKind::I32(cop) | CmpBranchKind::I64(cop) => {
                let is64 = matches!(kind, CmpBranchKind::I64(_));
                if prev_flags == Some(A64LiveFlags::IntRR { is64, a, b }) {
                    return (cmp_to_cond(cop), prev_flags);
                }
                if prev_flags == Some(A64LiveFlags::IntRR { is64, a: b, b: a }) {
                    return (cmp_to_cond(cop.swap()), prev_flags);
                }
                let ar = self.gp_read(a, SGP1);
                let br = self.gp_read(b, SGP2);
                self.asm.cmp_r(is64, ar, br);
                (cmp_to_cond(cop), Some(A64LiveFlags::IntRR { is64, a, b }))
            }
            CmpBranchKind::I32Imm(cop, imm) | CmpBranchKind::I64Imm(cop, imm) => {
                let is64 = matches!(kind, CmpBranchKind::I64Imm(..));
                if prev_flags == Some(A64LiveFlags::IntRI { is64, a, imm }) {
                    return (cmp_to_cond(cop), prev_flags);
                }
                let ar = self.gp_read(a, SGP1);
                if (0..4096).contains(&imm) {
                    self.asm.cmp_imm(is64, ar, imm as u16);
                } else {
                    if is64 {
                        self.asm.mov_imm64(SGP2, imm as i64 as u64);
                    } else {
                        self.asm.mov_imm32(SGP2, imm as u32);
                    }
                    self.asm.cmp_r(is64, ar, SGP2);
                }
                (cmp_to_cond(cop), Some(A64LiveFlags::IntRI { is64, a, imm }))
            }
            _ => unreachable!("expected integer CmpBranchKind"),
        }
    }

    fn emit_fp_cmp_set(&mut self, is64: bool, op: CmpOp, dst: Reg, a: VReg, b: VReg) {
        self.asm.fcmp(is64, a, b);
        match op {
            CmpOp::Eq => self.asm.cset(false, dst, Cond::Eq),
            CmpOp::Ne => self.asm.cset(false, dst, Cond::Ne),
            CmpOp::LtS => self.asm.cset(false, dst, Cond::Mi), // N=1 (strictly <, false on NaN!)
            CmpOp::LeS => self.asm.cset(false, dst, Cond::Ls), // C=0 || Z=1 (<=, false on NaN!)
            CmpOp::GtS => self.asm.cset(false, dst, Cond::Gt), // Z=0 && N==V (>, false on NaN!)
            CmpOp::GeS => self.asm.cset(false, dst, Cond::Ge), // N==V (>=, false on NaN!)
            _ => unreachable!("invalid FP CmpOp {op:?}"),
        }
    }

    pub(super) fn fp_cmp_branch_cond(op: CmpOp) -> Cond {
        match op {
            CmpOp::Eq => Cond::Eq,
            CmpOp::Ne => Cond::Ne,
            CmpOp::LtS => Cond::Mi,
            CmpOp::LeS => Cond::Ls,
            CmpOp::GtS => Cond::Gt,
            CmpOp::GeS => Cond::Ge,
            _ => unreachable!("invalid FP CmpOp {op:?}"),
        }
    }

    fn emit_trunc(&mut self, op: TruncOp, dst: Reg, src: VReg) {
        let inv = self.trap_label(TRAP_INVALID_CONV);
        let ovf = self.trap_label(TRAP_INT_OVERFLOW);
        match op {
            // ARMv8-A `fcvtzs` / `fcvtzu` natively implements Wasm saturating trunc semantics in 1 instruction!
            TruncOp::I32F32SatS => self.asm.fcvtzs(false, false, dst, src),
            TruncOp::I32F32SatU => self.asm.fcvtzu(false, false, dst, src),
            TruncOp::I32F64SatS => self.asm.fcvtzs(false, true, dst, src),
            TruncOp::I32F64SatU => self.asm.fcvtzu(false, true, dst, src),
            TruncOp::I64F32SatS => self.asm.fcvtzs(true, false, dst, src),
            TruncOp::I64F32SatU => self.asm.fcvtzu(true, false, dst, src),
            TruncOp::I64F64SatS => self.asm.fcvtzs(true, true, dst, src),
            TruncOp::I64F64SatU => self.asm.fcvtzu(true, true, dst, src),
            // Trapping truncs: check NaN (TRAP_INVALID_CONV) and exact IEEE-754 bounds (TRAP_INT_OVERFLOW).
            TruncOp::I32F32S
            | TruncOp::I32F32U
            | TruncOp::I32F64S
            | TruncOp::I32F64U
            | TruncOp::I64F32S
            | TruncOp::I64F32U
            | TruncOp::I64F64S
            | TruncOp::I64F64U => {
                let is_f64 = matches!(
                    op,
                    TruncOp::I32F64S | TruncOp::I32F64U | TruncOp::I64F64S | TruncOp::I64F64U
                );
                let is_i64 = matches!(
                    op,
                    TruncOp::I64F32S | TruncOp::I64F32U | TruncOp::I64F64S | TruncOp::I64F64U
                );
                let is_signed = matches!(
                    op,
                    TruncOp::I32F32S | TruncOp::I32F64S | TruncOp::I64F32S | TruncOp::I64F64S
                );
                // 1. NaN check: `fcmp src, src; b.vs trap_inv_conv`.
                self.asm.fcmp(is_f64, src, src);
                self.asm.b_cond(Cond::Vs, inv);
                // 2. Bounds check (exclusive upper bound `hi`, inclusive/exclusive lower bound `lo`).
                let (lo_bits, lo_strict, hi_bits): (u64, bool, u64) = match op {
                    TruncOp::I32F32S => (
                        (-2147483648.0f32).to_bits() as u64,
                        false,
                        2147483648.0f32.to_bits() as u64,
                    ),
                    TruncOp::I32F32U => (
                        (-1.0f32).to_bits() as u64,
                        true,
                        4294967296.0f32.to_bits() as u64,
                    ),
                    TruncOp::I32F64S => (
                        (-2147483649.0f64).to_bits(),
                        true,
                        2147483648.0f64.to_bits(),
                    ),
                    TruncOp::I32F64U => ((-1.0f64).to_bits(), true, 4294967296.0f64.to_bits()),
                    TruncOp::I64F32S => (
                        (-9223372036854775808.0f32).to_bits() as u64,
                        false,
                        9223372036854775808.0f32.to_bits() as u64,
                    ),
                    TruncOp::I64F32U => (
                        (-1.0f32).to_bits() as u64,
                        true,
                        18446744073709551616.0f32.to_bits() as u64,
                    ),
                    TruncOp::I64F64S => (
                        (-9223372036854775808.0f64).to_bits(),
                        false,
                        9223372036854775808.0f64.to_bits(),
                    ),
                    TruncOp::I64F64U => (
                        (-1.0f64).to_bits(),
                        true,
                        18446744073709551616.0f64.to_bits(),
                    ),
                    _ => unreachable!(),
                };
                if is_f64 {
                    self.asm.mov_imm64(SGP3, lo_bits);
                    self.asm.fmov_fp_from_gp(true, SFP2, SGP3);
                } else {
                    self.asm.mov_imm32(SGP3, lo_bits as u32);
                    self.asm.fmov_fp_from_gp(false, SFP2, SGP3);
                }
                self.asm.fcmp(is_f64, src, SFP2);
                self.asm
                    .b_cond(if lo_strict { Cond::Ls } else { Cond::Mi }, ovf);

                if is_f64 {
                    self.asm.mov_imm64(SGP3, hi_bits);
                    self.asm.fmov_fp_from_gp(true, SFP2, SGP3);
                } else {
                    self.asm.mov_imm32(SGP3, hi_bits as u32);
                    self.asm.fmov_fp_from_gp(false, SFP2, SGP3);
                }
                self.asm.fcmp(is_f64, src, SFP2);
                self.asm.b_cond(Cond::Ge, ovf);

                if is_signed {
                    self.asm.fcvtzs(is_i64, is_f64, dst, src);
                } else {
                    self.asm.fcvtzu(is_i64, is_f64, dst, src);
                }
            }
        }
    }

    fn emit_int_bin(&mut self, is64: bool, op: IntBinOp, dst_val: Val, a: Val, b: Val) {
        let ar = self.gp_read(a, SGP1);
        let br = self.gp_read(b, SGP2);
        let d = self.gp_write_reg(dst_val);
        match op {
            IntBinOp::Add => self.asm.add_r(is64, d, ar, br),
            IntBinOp::Sub => self.asm.sub_r(is64, d, ar, br),
            IntBinOp::Mul => self.asm.mul(is64, d, ar, br),
            IntBinOp::MulHiS => {
                debug_assert!(is64);
                self.asm.smulh(d, ar, br);
            }
            IntBinOp::MulHiU => {
                debug_assert!(is64);
                self.asm.umulh(d, ar, br);
            }
            IntBinOp::And => self.asm.and_r(is64, d, ar, br),
            IntBinOp::Or => self.asm.orr_r(is64, d, ar, br),
            IntBinOp::Xor => self.asm.eor_r(is64, d, ar, br),
            IntBinOp::Shl => self.asm.lslv(is64, d, ar, br),
            IntBinOp::ShrS => self.asm.asrv(is64, d, ar, br),
            IntBinOp::ShrU => self.asm.lsrv(is64, d, ar, br),
            IntBinOp::Rotr => self.asm.rorv(is64, d, ar, br),
            IntBinOp::Rotl => {
                // rotl(a, b) = ror(a, -b) (AArch64 rorv masks shift count mod 32/64 automatically!)
                self.asm.neg_r(is64, SGP3, br);
                self.asm.rorv(is64, d, ar, SGP3);
            }
            IntBinOp::DivU => {
                let div0 = self.trap_label(TRAP_DIV_ZERO);
                self.asm.cbz(is64, br, div0);
                self.asm.udiv(is64, d, ar, br);
            }
            IntBinOp::DivUNz => {
                self.asm.udiv(is64, d, ar, br);
            }
            IntBinOp::RemU => {
                let div0 = self.trap_label(TRAP_DIV_ZERO);
                self.asm.cbz(is64, br, div0);
                self.asm.udiv(is64, SGP3, ar, br);
                self.asm.msub(is64, d, SGP3, br, ar);
            }
            IntBinOp::RemUNz => {
                self.asm.udiv(is64, SGP3, ar, br);
                self.asm.msub(is64, d, SGP3, br, ar);
            }
            IntBinOp::DivS => {
                let div0 = self.trap_label(TRAP_DIV_ZERO);
                let ovf = self.trap_label(TRAP_INT_OVERFLOW);
                let ok = self.asm.new_label();
                self.asm.cbz(is64, br, div0);
                if is64 {
                    self.asm.mov_imm64(SGP3, u64::MAX);
                } else {
                    self.asm.mov_imm32(SGP3, u32::MAX);
                }
                self.asm.cmp_r(is64, br, SGP3);
                self.asm.b_cond(Cond::Ne, ok);
                if is64 {
                    self.asm.mov_imm64(SGP3, i64::MIN as u64);
                } else {
                    self.asm.mov_imm32(SGP3, i32::MIN as u32);
                }
                self.asm.cmp_r(is64, ar, SGP3);
                self.asm.b_cond(Cond::Eq, ovf);
                self.asm.bind(ok);
                self.asm.sdiv(is64, d, ar, br);
            }
            IntBinOp::RemS => {
                // Note: ARMv8 `sdiv(MIN, -1)` returns `MIN`, and `msub(MIN, -1, MIN) == 0`!
                // Zero overflow trap needed on `RemS`, ONLY div-by-zero check!
                let div0 = self.trap_label(TRAP_DIV_ZERO);
                self.asm.cbz(is64, br, div0);
                self.asm.sdiv(is64, SGP3, ar, br);
                self.asm.msub(is64, d, SGP3, br, ar);
            }
        }
        self.gp_commit(dst_val, d);
    }

    fn emit_int_bin_imm(&mut self, is64: bool, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        let ar = self.gp_read(a, SGP1);
        let d = self.gp_write_reg(dst_val);
        match op {
            IntBinOp::Add => {
                self.asm.add_i32_checked(is64, d, ar, imm, SGP3);
                self.gp_commit(dst_val, d);
                return;
            }
            IntBinOp::Sub => {
                if let Some(neg) = imm.checked_neg() {
                    self.asm.add_i32_checked(is64, d, ar, neg, SGP3);
                    self.gp_commit(dst_val, d);
                    return;
                }
            }
            IntBinOp::Shl => {
                self.asm.lsl_imm(is64, d, ar, imm as u8);
                self.gp_commit(dst_val, d);
                return;
            }
            IntBinOp::ShrS => {
                self.asm.asr_imm(is64, d, ar, imm as u8);
                self.gp_commit(dst_val, d);
                return;
            }
            IntBinOp::ShrU => {
                self.asm.lsr_imm(is64, d, ar, imm as u8);
                self.gp_commit(dst_val, d);
                return;
            }
            IntBinOp::Rotr => {
                self.asm.ror_imm(is64, d, ar, imm as u8);
                self.gp_commit(dst_val, d);
                return;
            }
            IntBinOp::Rotl => {
                let w = if is64 { 64u8 } else { 32u8 };
                let sh = (imm as u8) & (w - 1);
                self.asm.ror_imm(is64, d, ar, (w - sh) & (w - 1));
                self.gp_commit(dst_val, d);
                return;
            }
            IntBinOp::Mul => {
                // Strength-reduce small/power-of-two constant multiplies into 1–2 single-cycle
                // shifted `add`/`sub`/`lsl` ops instead of `mov_imm + mul`.
                let imm64 = imm as i64;
                let neg = imm64 < 0;
                let u = imm64.unsigned_abs();
                if u == 0 {
                    self.asm.movz(is64, d, 0, 0);
                    self.gp_commit(dst_val, d);
                    return;
                }
                let tz = u.trailing_zeros() as u8;
                let odd = u >> tz;
                let w = if is64 { 64u8 } else { 32u8 };
                if tz < w {
                    if odd == 1 {
                        if tz == 0 {
                            if neg {
                                self.asm.neg_r(is64, d, ar);
                            } else {
                                self.asm.mov_r(is64, d, ar);
                            }
                        } else {
                            self.asm.lsl_imm(is64, d, ar, tz);
                            if neg {
                                self.asm.neg_r(is64, d, d);
                            }
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    if (!neg || tz == 0)
                        && let Some(k) = (1u8..=6u8).find(|&k| odd == (1u64 << k) + 1)
                    {
                        self.asm.add_r_lsl(is64, d, ar, ar, k);
                        if tz > 0 {
                            self.asm.lsl_imm(is64, d, d, tz);
                        }
                        if neg {
                            self.asm.neg_r(is64, d, d);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    if tz == 0
                        && let Some(k) = (3u8..=6u8).find(|&k| odd == (1u64 << k) - 1)
                    {
                        if neg {
                            self.asm.sub_r_lsl(is64, d, ar, ar, k);
                        } else {
                            self.asm.lsl_imm(is64, SGP2, ar, k);
                            self.asm.sub_r(is64, d, SGP2, ar);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    if !neg && tz == 0 {
                        let pair = match odd {
                            25 => Some((2u8, 2u8)),
                            27 => Some((1u8, 3u8)),
                            45 => Some((2u8, 3u8)),
                            81 => Some((3u8, 3u8)),
                            _ => None,
                        };
                        if let Some((k1, k2)) = pair {
                            self.asm.add_r_lsl(is64, SGP2, ar, ar, k1);
                            self.asm.add_r_lsl(is64, d, SGP2, SGP2, k2);
                            self.gp_commit(dst_val, d);
                            return;
                        }
                    }
                }
            }
            _ => {}
        }
        // Fallback: materialize immediate in SGP2 and reuse general register op.
        if is64 {
            self.asm.mov_imm64(SGP2, imm as i64 as u64);
        } else {
            self.asm.mov_imm32(SGP2, imm as u32);
        }
        match op {
            IntBinOp::Sub => self.asm.sub_r(is64, d, ar, SGP2),
            IntBinOp::Mul => self.asm.mul(is64, d, ar, SGP2),
            IntBinOp::And => self.asm.and_r(is64, d, ar, SGP2),
            IntBinOp::Or => self.asm.orr_r(is64, d, ar, SGP2),
            IntBinOp::Xor => self.asm.eor_r(is64, d, ar, SGP2),
            IntBinOp::DivU | IntBinOp::DivUNz => {
                if imm == 0 {
                    let div0 = self.trap_label(TRAP_DIV_ZERO);
                    self.asm.b(div0);
                } else {
                    self.asm.udiv(is64, d, ar, SGP2);
                }
            }
            IntBinOp::RemU | IntBinOp::RemUNz => {
                if imm == 0 {
                    let div0 = self.trap_label(TRAP_DIV_ZERO);
                    self.asm.b(div0);
                } else {
                    self.asm.udiv(is64, SGP3, ar, SGP2);
                    self.asm.msub(is64, d, SGP3, SGP2, ar);
                }
            }
            IntBinOp::DivS => {
                if imm == 0 {
                    let div0 = self.trap_label(TRAP_DIV_ZERO);
                    self.asm.b(div0);
                } else {
                    if imm == -1 {
                        let ovf = self.trap_label(TRAP_INT_OVERFLOW);
                        if is64 {
                            self.asm.mov_imm64(SGP3, i64::MIN as u64);
                        } else {
                            self.asm.mov_imm32(SGP3, i32::MIN as u32);
                        }
                        self.asm.cmp_r(is64, ar, SGP3);
                        self.asm.b_cond(Cond::Eq, ovf);
                    }
                    self.asm.sdiv(is64, d, ar, SGP2);
                }
            }
            IntBinOp::RemS => {
                if imm == 0 {
                    let div0 = self.trap_label(TRAP_DIV_ZERO);
                    self.asm.b(div0);
                } else {
                    self.asm.sdiv(is64, SGP3, ar, SGP2);
                    self.asm.msub(is64, d, SGP3, SGP2, ar);
                }
            }
            _ => unreachable!(),
        }
        self.gp_commit(dst_val, d);
    }

    pub(super) fn emit_inst(
        &mut self,
        res: Option<Val>,
        op: Op,
        bounds_check_guard_covered: bool,
    ) -> Result<(), String> {
        let prev_flags = self.live_flags.take();
        match op {
            Op::Copy(src) => {
                let r = res.unwrap();
                let dl = MoveLoc::from(self.loc(r));
                let sl = MoveLoc::from(self.loc(src));
                let ty = self.ty(r);
                if dl != sl {
                    emit_single_move(&mut self.asm, dl, sl, ty);
                } else {
                    self.live_flags = prev_flags;
                }
                self.propagate_young(r, src);
            }
            Op::ConstI32(c) => {
                let r = res.unwrap();
                if matches!(self.loc(r), A64Loc::Remat(_)) {
                    return Ok(());
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_imm32(d, c as u32);
                self.gp_commit(r, d);
            }
            Op::ConstI64(c) => {
                let r = res.unwrap();
                if matches!(self.loc(r), A64Loc::Remat(_)) {
                    return Ok(());
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_imm64(d, c as u64);
                self.gp_commit(r, d);
            }
            Op::ConstF32(bits) => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                self.asm.mov_imm32(SGP1, bits);
                self.asm.fmov_fp_from_gp(false, d, SGP1);
                self.fp_commit(r, d);
            }
            Op::ConstF64(bits) => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                self.asm.mov_imm64(SGP1, bits);
                self.asm.fmov_fp_from_gp(true, d, SGP1);
                self.fp_commit(r, d);
            }
            Op::I32Eqz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.cmp_imm(false, ar, 0);
                self.asm.cset(false, d, Cond::Eq);
                self.gp_commit(r, d);
            }
            Op::I64Eqz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.cmp_imm(true, ar, 0);
                self.asm.cset(false, d, Cond::Eq);
                self.gp_commit(r, d);
            }
            Op::I32Clz(a) | Op::I64Clz(a) => {
                let is64 = matches!(op, Op::I64Clz(_));
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.clz(is64, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Ctz(a) | Op::I64Ctz(a) => {
                let is64 = matches!(op, Op::I64Ctz(_));
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.rbit(is64, d, ar);
                self.asm.clz(is64, d, d);
                self.gp_commit(r, d);
            }
            Op::I32Popcnt(a) | Op::I64Popcnt(a) => {
                let is64 = matches!(op, Op::I64Popcnt(_));
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                if !is64 {
                    self.asm.uxtw(SGP2, ar);
                    self.asm.fmov_fp_from_gp(true, SFP1, SGP2);
                } else {
                    self.asm.fmov_fp_from_gp(true, SFP1, ar);
                }
                self.asm.cnt_v(false, SFP1, SFP1);
                self.asm.addv_8b(SFP1, SFP1);
                self.asm.umov(0, d, SFP1, 0);
                self.gp_commit(r, d);
            }
            Op::I32WrapI64(a) | Op::I64ExtendI32U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                if self.is_upper32_zero(a) {
                    if d != ar {
                        self.asm.mov_r(true, d, ar);
                    }
                } else {
                    self.asm.uxtw(d, ar);
                }
                self.gp_commit(r, d);
            }
            Op::I64ExtendI32S(a) | Op::I64Extend32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.sxtw(d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Extend8S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.sxtb(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Extend16S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.sxth(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Extend8S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.sxtb(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Extend16S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.sxth(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Bin(bop, a, b) => self.emit_int_bin(false, bop, res.unwrap(), a, b),
            Op::I64Bin(bop, a, b) => self.emit_int_bin(true, bop, res.unwrap(), a, b),
            Op::I32BinImm(bop, a, imm) => {
                let r = res.unwrap();
                if matches!(self.loc(r), A64Loc::RematAddr { .. }) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                self.emit_int_bin_imm(false, bop, r, a, imm);
            }
            Op::I64BinImm(bop, a, imm) => {
                let r = res.unwrap();
                if matches!(self.loc(r), A64Loc::RematAddr { .. }) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                self.emit_int_bin_imm(true, bop, r, a, imm);
            }
            Op::AddScaled {
                is64,
                base,
                idx,
                shift,
                disp,
            } => {
                let r = res.unwrap();
                let br = self.gp_read(base, SGP1);
                let ir = self.gp_read(idx, SGP2);
                let d = self.gp_write_reg(r);
                self.asm.add_r_lsl(is64, d, br, ir, shift);
                if disp != 0 {
                    if disp > 0 && disp < 4096 {
                        self.asm.add_imm(is64, d, d, disp as u16);
                    } else if disp < 0 && disp > -4096 {
                        self.asm.sub_imm(is64, d, d, (-disp) as u16);
                    } else {
                        self.asm.mov_imm64(SGP3, i64::from(disp) as u64);
                        self.asm.add_r(is64, d, d, SGP3);
                    }
                }
                self.gp_commit(r, d);
            }
            Op::I32Cmp(cop, a, b) | Op::I64Cmp(cop, a, b) => {
                let is64 = matches!(op, Op::I64Cmp(..));
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let br = self.gp_read(b, SGP2);
                let d = self.gp_write_reg(r);
                self.asm.cmp_r(is64, ar, br);
                self.asm.cset(false, d, cmp_to_cond(cop));
                self.gp_commit(r, d);
            }
            Op::I32CmpImm(cop, a, imm) | Op::I64CmpImm(cop, a, imm) => {
                let is64 = matches!(op, Op::I64CmpImm(..));
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.gp_write_reg(r);
                if (0..4096).contains(&imm) {
                    self.asm.cmp_imm(is64, ar, imm as u16);
                } else {
                    if is64 {
                        self.asm.mov_imm64(SGP2, imm as i64 as u64);
                    } else {
                        self.asm.mov_imm32(SGP2, imm as u32);
                    }
                    self.asm.cmp_r(is64, ar, SGP2);
                }
                self.asm.cset(false, d, cmp_to_cond(cop));
                self.gp_commit(r, d);
            }
            Op::F32Cmp(cop, a, b) | Op::F64Cmp(cop, a, b) => {
                let is64 = matches!(op, Op::F64Cmp(..));
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let br = self.fp_read(b, SFP2);
                let d = self.gp_write_reg(r);
                self.emit_fp_cmp_set(is64, cop, d, ar, br);
                self.gp_commit(r, d);
            }
            Op::F32Un(uop, a) | Op::F64Un(uop, a) => {
                let is64 = matches!(op, Op::F64Un(..));
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.fp_write_reg(r);
                match uop {
                    FloatUnOp::Abs => self.asm.fabs(is64, d, ar),
                    FloatUnOp::Neg => self.asm.fneg(is64, d, ar),
                    FloatUnOp::Sqrt => self.asm.fsqrt(is64, d, ar),
                    FloatUnOp::Ceil => self.asm.frintp(is64, d, ar),
                    FloatUnOp::Floor => self.asm.frintm(is64, d, ar),
                    FloatUnOp::Trunc => self.asm.frintz(is64, d, ar),
                    FloatUnOp::Nearest => self.asm.frintn(is64, d, ar),
                }
                self.fp_commit(r, d);
            }
            Op::F32Bin(bop, a, b) | Op::F64Bin(bop, a, b) => {
                let is64 = matches!(op, Op::F64Bin(..));
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let br = self.fp_read(b, SFP2);
                let d = self.fp_write_reg(r);
                match bop {
                    FloatBinOp::Add => self.asm.fadd(is64, d, ar, br),
                    FloatBinOp::Sub => self.asm.fsub(is64, d, ar, br),
                    FloatBinOp::Mul => self.asm.fmul(is64, d, ar, br),
                    FloatBinOp::Div => self.asm.fdiv(is64, d, ar, br),
                    FloatBinOp::Min => self.asm.fmin(is64, d, ar, br),
                    FloatBinOp::Max => self.asm.fmax(is64, d, ar, br),
                    FloatBinOp::Copysign => {
                        self.asm.fmov_gp_from_fp(is64, SGP1, ar);
                        self.asm.fmov_gp_from_fp(is64, SGP2, br);
                        if is64 {
                            self.asm.mov_imm64(SGP3, 0x8000_0000_0000_0000);
                        } else {
                            self.asm.mov_imm32(SGP3, 0x8000_0000);
                        }
                        self.asm.bic_r(is64, SGP1, SGP1, SGP3);
                        self.asm.and_r(is64, SGP2, SGP2, SGP3);
                        self.asm.orr_r(is64, SGP1, SGP1, SGP2);
                        self.asm.fmov_fp_from_gp(is64, d, SGP1);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::F32DemoteF64(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.fp_write_reg(r);
                self.asm.fcvt_s_d(d, ar);
                self.fp_commit(r, d);
            }
            Op::F64PromoteF32(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.fp_write_reg(r);
                self.asm.fcvt_d_s(d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.scvtf(false, false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI32U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.ucvtf(false, false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI64S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.scvtf(true, false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI64U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.ucvtf(true, false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.scvtf(false, true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI32U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.ucvtf(false, true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI64S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.scvtf(true, true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI64U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.ucvtf(true, true, d, ar);
                self.fp_commit(r, d);
            }
            Op::I32ReinterpretF32(a) | Op::I64ReinterpretF64(a) => {
                let is64 = matches!(op, Op::I64ReinterpretF64(_));
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.gp_write_reg(r);
                self.asm.fmov_gp_from_fp(is64, d, ar);
                self.gp_commit(r, d);
            }
            Op::F32ReinterpretI32(a) | Op::F64ReinterpretI64(a) => {
                let is64 = matches!(op, Op::F64ReinterpretI64(_));
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let d = self.fp_write_reg(r);
                self.asm.fmov_fp_from_gp(is64, d, ar);
                self.fp_commit(r, d);
            }
            Op::Trunc(top, a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.gp_write_reg(r);
                self.emit_trunc(top, d, ar);
                self.gp_commit(r, d);
            }
            Op::Select { cond, a, b } => {
                let r = res.unwrap();
                let cr = self.gp_read(cond, SGP3);
                self.asm.cmp_imm(false, cr, 0);
                let ty = self.ty(r);
                if ty == Ty::V128 {
                    let lbl_f = self.asm.new_label();
                    let lbl_d = self.asm.new_label();
                    let ar = self.fp_read(a, SFP1);
                    let br = self.fp_read(b, SFP2);
                    let d = self.fp_write_reg(r);
                    self.asm.b_cond(Cond::Eq, lbl_f);
                    self.asm.mov_16b(d, ar);
                    self.asm.b(lbl_d);
                    self.asm.bind(lbl_f);
                    self.asm.mov_16b(d, br);
                    self.asm.bind(lbl_d);
                    self.fp_commit(r, d);
                } else if ty.is_fp() {
                    let ar = self.fp_read(a, SFP1);
                    let br = self.fp_read(b, SFP2);
                    let d = self.fp_write_reg(r);
                    self.asm.fcsel(ty == Ty::F64, d, ar, br, Cond::Ne);
                    self.fp_commit(r, d);
                } else {
                    let ar = self.gp_read(a, SGP1);
                    let br = self.gp_read(b, SGP2);
                    let d = self.gp_write_reg(r);
                    self.asm.csel(ty == Ty::I64, d, ar, br, Cond::Ne);
                    self.gp_commit(r, d);
                }
            }
            Op::CmpSelect { kind, a, b, tv, fv } => {
                let r = res.unwrap();
                let ty = self.ty(r);
                let (cond, next_flags) = match kind {
                    CmpBranchKind::I32(_)
                    | CmpBranchKind::I64(_)
                    | CmpBranchKind::I32Imm(..)
                    | CmpBranchKind::I64Imm(..) => {
                        self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b)
                    }
                    CmpBranchKind::F32(cop) | CmpBranchKind::F64(cop) => {
                        let is64 = matches!(kind, CmpBranchKind::F64(_));
                        let ar = self.fp_read(a, SFP1);
                        let br = self.fp_read(b, SFP2);
                        self.asm.fcmp(is64, ar, br);
                        (Self::fp_cmp_branch_cond(cop), None)
                    }
                };
                // Neither `gp_read`/`fp_read`/`emit_load_off`/`add_i32_checked`/`csel`/`fcsel`/`mov`
                // nor `gp_commit`/`fp_commit` modifies NZCV flags on AArch64, so we emit direct
                // `csel`/`fcsel`/`b.cond` with zero `cset + cmp` overhead and keep `live_flags` live!
                if ty == Ty::V128 {
                    let lbl_f = self.asm.new_label();
                    let lbl_d = self.asm.new_label();
                    let tr = self.fp_read(tv, SFP1);
                    let fr = self.fp_read(fv, SFP2);
                    let d = self.fp_write_reg(r);
                    self.asm.b_cond(cond.invert(), lbl_f);
                    self.asm.mov_16b(d, tr);
                    self.asm.b(lbl_d);
                    self.asm.bind(lbl_f);
                    self.asm.mov_16b(d, fr);
                    self.asm.bind(lbl_d);
                    self.fp_commit(r, d);
                } else if ty.is_fp() {
                    let tr = self.fp_read(tv, SFP1);
                    let fr = self.fp_read(fv, SFP2);
                    let d = self.fp_write_reg(r);
                    self.asm.fcsel(ty == Ty::F64, d, tr, fr, cond);
                    self.fp_commit(r, d);
                } else {
                    let tr = self.gp_read(tv, SGP1);
                    let fr = self.gp_read(fv, SGP2);
                    let d = self.gp_write_reg(r);
                    self.asm.csel(ty == Ty::I64, d, tr, fr, cond);
                    self.gp_commit(r, d);
                }
                self.live_flags = next_flags;
            }
            Op::GlobalGet(..)
            | Op::GlobalSet(..)
            | Op::TableGet { .. }
            | Op::TableSet { .. }
            | Op::BoundsCheck { .. }
            | Op::Load { .. }
            | Op::LoadScaled { .. }
            | Op::Store { .. }
            | Op::StoreScaled { .. }
            | Op::V128LoadLane { .. }
            | Op::V128StoreLane { .. }
            | Op::MemSize
            | Op::MemGrow(..)
            | Op::MemCopy { .. }
            | Op::MemFill { .. }
            | Op::LoadMem { .. }
            | Op::StoreMem { .. }
            | Op::V128LoadLaneMem { .. }
            | Op::V128StoreLaneMem { .. }
            | Op::MemSizeIdx(..)
            | Op::MemByteLen(..)
            | Op::MemGrowIdx { .. }
            | Op::MemCopyIdx { .. }
            | Op::MemFillIdx { .. }
            | Op::MemInit { .. }
            | Op::DataDrop(..)
            | Op::TableInit { .. }
            | Op::ElemDrop(..)
            | Op::TableCopy { .. }
            | Op::TableGrow { .. }
            | Op::TableSize(..)
            | Op::TableFill { .. }
            | Op::MemCopyConst { .. }
            | Op::MemFillConst { .. } => {
                self.emit_memory_inst(res, op, bounds_check_guard_covered)?
            }
            Op::ConstV128(..)
            | Op::MemByteSum { .. }
            | Op::MemByteBlur3Div { .. }
            | Op::F64AxpyLoop { .. }
            | Op::VecElemLoop { .. }
            | Op::VecReduceLoop { .. }
            | Op::F64x4BinMem { .. }
            | Op::SimdOuterLoop { .. }
            | Op::Avx2ByteMask32 { .. }
            | Op::SlpWideChain { .. }
            | Op::V128Splat { .. }
            | Op::V128ExtractLane { .. }
            | Op::V128ReplaceLane { .. }
            | Op::V128Shuffle { .. }
            | Op::V128ToI32 { .. }
            | Op::V128Un { .. }
            | Op::V128Bin { .. }
            | Op::V128Shift { .. } => self.emit_simd_inst(res, op)?,
            Op::V128Ternary { op, a, b, c } if matches!(op, 0xfa05..=0xfa08) => {
                self.emit_v128_fma(res, op, a, b, c)
            }
            Op::V128Ternary {
                op: 0xfd52,
                a,
                b,
                c,
            } => self.emit_v128_bitselect(res, a, b, c),
            Op::Call { .. }
            | Op::CallIndirect { .. }
            | Op::ExnAlloc { .. }
            | Op::ExnSetActive(..)
            | Op::ExnGetActive
            | Op::ExnClearActive
            | Op::ExnGetTag(..)
            | Op::ExnGetPayload { .. }
            | Op::PgoFuncEnter(..)
            | Op::PgoRecordCi { .. }
            | Op::CiCheckTarget { .. }
            | Op::TagId(..)
            | Op::FuncRef(..) => self.emit_call_inst(res, op)?,
            Op::ContNew { .. }
            | Op::ContBind { .. }
            | Op::ContSuspend { .. }
            | Op::ContSwitch { .. }
            | Op::ContResume { .. }
            | Op::ContReadResult { .. } => self.emit_cont_inst(res, op)?,
            Op::GcNull
            | Op::ExternNull
            | Op::GcConstI31(..)
            | Op::ExternConstI31(..)
            | Op::RefEq(..)
            | Op::RefI31(..)
            | Op::I31GetS(..)
            | Op::I31GetU(..)
            | Op::ExternConvertAny(..)
            | Op::AnyConvertExtern(..)
            | Op::StructNew { .. }
            | Op::StructNewDefault(..)
            | Op::StructNewDesc { .. }
            | Op::StructNewDefaultDesc { .. }
            | Op::RefGetDesc { .. }
            | Op::StructGet { .. }
            | Op::StructSet { .. }
            | Op::ArrayNew { .. }
            | Op::ArrayNewDefault { .. }
            | Op::ArrayNewFixed { .. }
            | Op::ArrayNewData { .. }
            | Op::ArrayNewElem { .. }
            | Op::ArrayGet { .. }
            | Op::ArraySet { .. }
            | Op::ArrayLen(..)
            | Op::ArrayFill { .. }
            | Op::ArrayCopy { .. }
            | Op::ArrayInitData { .. }
            | Op::ArrayInitElem { .. }
            | Op::RefTest { .. }
            | Op::RefCast { .. }
            | Op::RefTestDescEq { .. }
            | Op::RefCastDescEq { .. } => self.emit_gc_inst(res, op)?,
            Op::AtomicFence
            | Op::AtomicLoad { .. }
            | Op::AtomicStore { .. }
            | Op::AtomicRmw { .. }
            | Op::AtomicCmpxchg { .. }
            | Op::AtomicWait { .. }
            | Op::AtomicNotify { .. } => self.emit_atomic_inst(res, op)?,
            Op::Trap(code) => {
                let lbl = self.trap_label(code);
                self.asm.b(lbl);
            }
            other => {
                return Err(format!("aarch64: unsupported IR op {other:?}"));
            }
        }
        Ok(())
    }
}
