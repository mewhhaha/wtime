//! Scalar instruction lowering, flag reuse, and instruction dispatch.

use super::moves::{MoveLoc, emit_single_move};
use super::{LiveFlags, Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2};
use crate::x64::HELPER_TRUNC_BASE;
use crate::x64::asm::{Asm, Cond, Gp, Mem, RelocTarget, Xmm};
use crate::x64::ir::{
    CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, GcFieldLoadKind, IntBinOp, LoadKind, Op, Ty, Val,
    VecReduceKind,
};
use crate::x64::regalloc::{Loc, RematConst};

/// Exact Granlund–Montgomery unsigned division constants (Hacker's Delight Fig. 10-2)
/// for `w`-bit (`32` or `64`) unsigned `n / d` (`d >= 2`, non-power-of-two).
/// Returns `(magic, shift, add)`:
/// - `!add`: `q = mulhi_u(n, magic) >> shift`
/// - `add`:  `t = mulhi_u(n, magic); q = (((n - t) >> 1) + t) >> (shift - 1)`
pub(crate) fn magic_u(w: u32, d: u64) -> (u64, u32, bool) {
    let two_w_1: u128 = 1u128 << (w - 1);
    let max_u: u128 = (two_w_1 << 1) - 1;
    let d128 = d as u128;
    let nc = max_u - ((max_u + 1) % d128);
    let mut p = w - 1;
    let mut q1 = two_w_1 / nc;
    let mut r1 = two_w_1 - q1 * nc;
    let mut q2 = (two_w_1 - 1) / d128;
    let mut r2 = (two_w_1 - 1) - q2 * d128;
    let mut add = false;
    loop {
        p += 1;
        if r1 >= nc - r1 {
            q1 = 2 * q1 + 1;
            r1 = 2 * r1 - nc;
        } else {
            q1 *= 2;
            r1 *= 2;
        }
        if r2 + 1 >= d128 - r2 {
            if q2 >= two_w_1 - 1 {
                add = true;
            }
            q2 = 2 * q2 + 1;
            r2 = 2 * r2 + 1 - d128;
        } else {
            if q2 >= two_w_1 {
                add = true;
            }
            q2 *= 2;
            r2 = 2 * r2 + 1;
        }
        let delta = d128 - 1 - r2;
        if !(p < 2 * w && (q1 < delta || (q1 == delta && r1 == 0))) {
            break;
        }
    }
    let magic = ((q2 + 1) & max_u) as u64;
    (magic, p - w, add)
}

/// Exact Granlund–Montgomery signed division constants (Hacker's Delight Fig. 10-1)
/// for `w`-bit (`32` or `64`) signed `n / d` (`|d| >= 2`, `d != MIN`).
/// Returns `(magic_sign_ext_i64, shift, add_sub)` where `add_sub` is `+1`, `-1`, or `0`.
pub(in crate::x64) fn magic_s(w: u32, d: i64) -> (i64, u32, i8) {
    let two_w_1: u128 = 1u128 << (w - 1);
    let ad = d.unsigned_abs() as u128;
    let t = two_w_1 + u128::from(d < 0);
    let anc = t - 1 - (t % ad);
    let mut p = w - 1;
    let mut q1 = two_w_1 / anc;
    let mut r1 = two_w_1 - q1 * anc;
    let mut q2 = two_w_1 / ad;
    let mut r2 = two_w_1 - q2 * ad;
    loop {
        p += 1;
        q1 *= 2;
        r1 *= 2;
        if r1 >= anc {
            q1 += 1;
            r1 -= anc;
        }
        q2 *= 2;
        r2 *= 2;
        if r2 >= ad {
            q2 += 1;
            r2 -= ad;
        }
        let delta = ad - r2;
        if !(q1 < delta || (q1 == delta && r1 == 0)) {
            break;
        }
    }
    let mut mag = (q2 + 1) as u64;
    if d < 0 {
        mag = mag.wrapping_neg();
    }
    let m_signed = if w == 32 {
        i64::from(mag as u32 as i32)
    } else {
        mag as i64
    };
    let add_sub = if d > 0 && m_signed < 0 {
        1
    } else if d < 0 && m_signed > 0 {
        -1
    } else {
        0
    };
    (m_signed, p - w, add_sub)
}

pub(super) fn cmp_to_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Eq => Cond::E,
        CmpOp::Ne => Cond::Ne,
        CmpOp::LtS => Cond::L,
        CmpOp::LtU => Cond::B,
        CmpOp::GtS => Cond::G,
        CmpOp::GtU => Cond::A,
        CmpOp::LeS => Cond::Le,
        CmpOp::LeU => Cond::Be,
        CmpOp::GeS => Cond::Ge,
        CmpOp::GeU => Cond::Ae,
    }
}

impl<'a> Lower<'a> {
    pub(super) fn is_upper32_zero(&mut self, v: Val) -> bool {
        if matches!(self.loc(v), Loc::Remat(RematConst::I32(_))) {
            return true;
        }
        if let Loc::Remat(RematConst::I64(c)) = self.loc(v) {
            return (c as u64) <= u32::MAX as u64;
        }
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
                            | Op::Avx2ByteMask32 { .. }
                            | Op::ArrayLen(_)
                            | Op::I31GetS(_)
                            | Op::I31GetU(_)
                            | Op::RefEq(..)
                            | Op::RefTest { .. } => true,
                            Op::StructGet { kind, .. } | Op::ArrayGet { kind, .. } => matches!(
                                kind,
                                GcFieldLoadKind::I8S
                                    | GcFieldLoadKind::I8U
                                    | GcFieldLoadKind::I16S
                                    | GcFieldLoadKind::I16U
                                    | GcFieldLoadKind::Val(Ty::I32)
                            ),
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
                                crate::x64::ir::SimdLaneKind::I8x16S
                                    | crate::x64::ir::SimdLaneKind::I8x16U
                                    | crate::x64::ir::SimdLaneKind::I16x8S
                                    | crate::x64::ir::SimdLaneKind::I16x8U
                                    | crate::x64::ir::SimdLaneKind::I32x4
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
    fn is_nonzero_non_nan_fp_const(&mut self, v: Val) -> bool {
        match self.loc(v) {
            Loc::Remat(RematConst::F32(bits)) => {
                return (bits & 0x7fff_ffff) != 0 && !f32::from_bits(bits).is_nan();
            }
            Loc::Remat(RematConst::F64(bits)) => {
                return (bits & 0x7fff_ffff_ffff_ffff) != 0 && !f64::from_bits(bits).is_nan();
            }
            _ => {}
        }
        let table = self.fp_nz_consts.get_or_insert_with(|| {
            let mut flags = vec![false; self.ir.val_tys.len()];
            for bb in &self.ir.blocks {
                for inst in &bb.insts {
                    if let Some(res) = inst.res {
                        match inst.op {
                            Op::ConstF32(bits)
                                if (bits & 0x7fff_ffff) != 0 && !f32::from_bits(bits).is_nan() =>
                            {
                                flags[res.0 as usize] = true;
                            }
                            Op::ConstF64(bits)
                                if (bits & 0x7fff_ffff_ffff_ffff) != 0
                                    && !f64::from_bits(bits).is_nan() =>
                            {
                                flags[res.0 as usize] = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            flags
        });
        table.get(v.0 as usize).copied().unwrap_or(false)
    }

    /// Emits `ucomiss`/`ucomisd lhs_reg, rhs_val`, folding spilled stack slots and RIP-relative
    /// non-zero FP constants directly into the memory operand.
    pub(super) fn emit_ucomi_rhs(&mut self, is64: bool, lhs_reg: Xmm, rhs_val: Val) {
        match self.loc(rhs_val) {
            Loc::Xmm(rx) => {
                if is64 {
                    self.asm.ucomisd(lhs_reg, rx);
                } else {
                    self.asm.ucomiss(lhs_reg, rx);
                }
            }
            Loc::Spill(off) => {
                let m = Mem::base_disp(Gp::Rsp, off);
                if is64 {
                    self.asm.ucomisd_xm(lhs_reg, m);
                } else {
                    self.asm.ucomiss_xm(lhs_reg, m);
                }
            }
            Loc::Remat(RematConst::F32(bits)) if !is64 && bits != 0 => {
                let loff = self.asm.intern_f32(bits);
                self.asm
                    .xmm_rip_op(None, 0x2e, lhs_reg, RelocTarget::LocalRodata(loff));
            }
            Loc::Remat(RematConst::F64(bits)) if is64 && bits != 0 => {
                let loff = self.asm.intern_f64(bits);
                self.asm
                    .xmm_rip_op(Some(0x66), 0x2e, lhs_reg, RelocTarget::LocalRodata(loff));
            }
            _ => {
                let rx = self.fp_read(rhs_val, SCRATCH_FP2);
                if is64 {
                    self.asm.ucomisd(lhs_reg, rx);
                } else {
                    self.asm.ucomiss(lhs_reg, rx);
                }
            }
        }
    }

    fn emit_int_bin(&mut self, is64: bool, op: IntBinOp, dst_val: Val, a: Val, b: Val) {
        match op {
            IntBinOp::MulHiS | IntBinOp::MulHiU => {
                // `regalloc` guarantees RAX & RDX are not live across this op.
                // Stage `b` into R10 first, then `a` into RAX (handles `a == RDX` or `b == RAX`).
                let br = self.gp_read(b, SCRATCH_GP2);
                if br != SCRATCH_GP2 {
                    self.asm.mov_rr(true, SCRATCH_GP2, br);
                }
                let ar = self.gp_read(a, Gp::Rax);
                if ar != Gp::Rax {
                    self.asm.mov_rr(true, Gp::Rax, ar);
                }
                if op == IntBinOp::MulHiS {
                    self.asm.imul1_r(true, SCRATCH_GP2);
                } else {
                    self.asm.mul_r(true, SCRATCH_GP2);
                }
                self.gp_commit(dst_val, Gp::Rdx);
            }
            IntBinOp::DivS
            | IntBinOp::DivU
            | IntBinOp::DivUNz
            | IntBinOp::RemS
            | IntBinOp::RemU
            | IntBinOp::RemUNz => {
                // `regalloc` guarantees RAX & RDX are not live across this op.
                // Load `b` into R10 first, then `a` into RAX (handles `a == RDX` or `b == RAX` cleanly).
                let br = self.gp_read(b, SCRATCH_GP2);
                if br != SCRATCH_GP2 {
                    self.asm.mov_rr(is64, SCRATCH_GP2, br);
                }
                let ar = self.gp_read(a, Gp::Rax);
                if ar != Gp::Rax {
                    self.asm.mov_rr(is64, Gp::Rax, ar);
                }
                if !matches!(op, IntBinOp::DivUNz | IntBinOp::RemUNz) {
                    let div0 = self.trap_div0_lbl();
                    self.asm.test_rr(is64, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, div0);
                }
                match op {
                    IntBinOp::DivS | IntBinOp::RemS => {
                        let normal = self.asm.new_label();
                        let done = self.asm.new_label();
                        self.asm.cmp_ri(is64, SCRATCH_GP2, -1);
                        self.asm.jcc(Cond::Ne, normal);
                        if is64 {
                            self.asm.mov_ri64(SCRATCH_GP1, i64::MIN as u64);
                            self.asm.cmp_rr(true, Gp::Rax, SCRATCH_GP1);
                        } else {
                            self.asm.cmp_ri(false, Gp::Rax, i32::MIN);
                        }
                        if op == IntBinOp::DivS {
                            let ovf = self.trap_int_ovf_lbl();
                            self.asm.jcc(Cond::E, ovf);
                        } else {
                            self.asm.jcc(Cond::Ne, normal);
                            self.asm.xor_rr(false, Gp::Rdx, Gp::Rdx);
                            self.asm.jmp(done);
                        }
                        self.asm.bind(normal);
                        if is64 {
                            self.asm.cqo();
                        } else {
                            self.asm.cdq();
                        }
                        self.asm.idiv_r(is64, SCRATCH_GP2);
                        self.asm.bind(done);
                        let res_reg = if op == IntBinOp::DivS {
                            Gp::Rax
                        } else {
                            Gp::Rdx
                        };
                        self.gp_commit(dst_val, res_reg);
                    }
                    IntBinOp::DivU | IntBinOp::DivUNz | IntBinOp::RemU | IntBinOp::RemUNz => {
                        self.asm.xor_rr(false, Gp::Rdx, Gp::Rdx);
                        self.asm.div_r(is64, SCRATCH_GP2);
                        let res_reg = if matches!(op, IntBinOp::DivU | IntBinOp::DivUNz) {
                            Gp::Rax
                        } else {
                            Gp::Rdx
                        };
                        self.gp_commit(dst_val, res_reg);
                    }
                    _ => unreachable!(),
                }
            }
            IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU | IntBinOp::Rotl | IntBinOp::Rotr => {
                if self.isa.has_bmi2
                    && matches!(op, IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU)
                {
                    let ar = self.gp_read(a, SCRATCH_GP1);
                    let br = self.gp_read(b, SCRATCH_GP2);
                    let d = self.gp_write_reg(dst_val);
                    match op {
                        IntBinOp::Shl => self.asm.shlx(is64, d, ar, br),
                        IntBinOp::ShrS => self.asm.sarx(is64, d, ar, br),
                        IntBinOp::ShrU => self.asm.shrx(is64, d, ar, br),
                        _ => unreachable!(),
                    }
                    self.gp_commit(dst_val, d);
                } else {
                    // `regalloc` guarantees RCX is not live across CL shifts, though `a` or `b`
                    // dying at this instruction may reside in RCX. Stage `b -> R10`, then `a -> d`
                    // (choosing `d != RCX`), then `R10 -> RCX` so neither operand can clobber the other.
                    let br = self.gp_read(b, SCRATCH_GP2);
                    if br != SCRATCH_GP2 {
                        self.asm.mov_rr(false, SCRATCH_GP2, br);
                    }
                    let mut d = self.gp_write_reg(dst_val);
                    if d == Gp::Rcx {
                        d = SCRATCH_GP1;
                    }
                    let ar = self.gp_read(a, d);
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.mov_rr(false, Gp::Rcx, SCRATCH_GP2);
                    match op {
                        IntBinOp::Shl => self.asm.shl_cl(is64, d),
                        IntBinOp::ShrS => self.asm.sar_cl(is64, d),
                        IntBinOp::ShrU => self.asm.shr_cl(is64, d),
                        IntBinOp::Rotl => self.asm.rol_cl(is64, d),
                        IntBinOp::Rotr => self.asm.ror_cl(is64, d),
                        _ => unreachable!(),
                    }
                    self.gp_commit(dst_val, d);
                }
            }
            _ => {
                let d = self.gp_write_reg(dst_val);
                // Memory-operand ALU fast path when rhs (or commutative lhs) is a spill slot and `d` is a real reg.
                let is_comm = matches!(
                    op,
                    IntBinOp::Add | IntBinOp::Mul | IntBinOp::And | IntBinOp::Or | IntBinOp::Xor
                );
                let mem_alu = |asm: &mut Asm, op: IntBinOp, is64: bool, dst: Gp, mem: Mem| match op
                {
                    IntBinOp::Add => asm.add_rm(is64, dst, mem),
                    IntBinOp::Sub => asm.sub_rm(is64, dst, mem),
                    IntBinOp::Mul => asm.imul_rm(is64, dst, mem),
                    IntBinOp::And => asm.and_rm(is64, dst, mem),
                    IntBinOp::Or => asm.or_rm(is64, dst, mem),
                    IntBinOp::Xor => asm.xor_rm(is64, dst, mem),
                    _ => unreachable!(),
                };
                let reg_alu = |asm: &mut Asm, op: IntBinOp, is64: bool, dst: Gp, src: Gp| match op {
                    IntBinOp::Add => asm.add_rr(is64, dst, src),
                    IntBinOp::Sub => asm.sub_rr(is64, dst, src),
                    IntBinOp::Mul => asm.imul_rr(is64, dst, src),
                    IntBinOp::And => asm.and_rr(is64, dst, src),
                    IntBinOp::Or => asm.or_rr(is64, dst, src),
                    IntBinOp::Xor => asm.xor_rr(is64, dst, src),
                    _ => unreachable!(),
                };
                match (self.loc(a), self.loc(b)) {
                    (Loc::Gp(ag), Loc::Spill(boff)) => {
                        let cached_b = self
                            .spill_cache
                            .lookup(b, self.asm.code.len())
                            .filter(|&r| r != d);
                        if d != ag {
                            self.asm.mov_rr(is64, d, ag);
                        }
                        if let Some(br) = cached_b {
                            reg_alu(&mut self.asm, op, is64, d, br);
                        } else {
                            mem_alu(&mut self.asm, op, is64, d, Mem::base_disp(Gp::Rsp, boff));
                        }
                        self.gp_commit(dst_val, d);
                        if op != IntBinOp::Mul {
                            self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
                        }
                        return;
                    }
                    (Loc::Spill(aoff), Loc::Gp(bg)) if is_comm => {
                        let cached_a = self
                            .spill_cache
                            .lookup(a, self.asm.code.len())
                            .filter(|&r| r != d);
                        if d != bg {
                            self.asm.mov_rr(is64, d, bg);
                        }
                        if let Some(ar) = cached_a {
                            reg_alu(&mut self.asm, op, is64, d, ar);
                        } else {
                            mem_alu(&mut self.asm, op, is64, d, Mem::base_disp(Gp::Rsp, aoff));
                        }
                        self.gp_commit(dst_val, d);
                        if op != IntBinOp::Mul {
                            self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
                        }
                        return;
                    }
                    _ => {}
                }
                let ar = self.gp_read(a, SCRATCH_GP1);
                let br = self.gp_read(b, SCRATCH_GP2);
                // 3-operand `lea d, [ar + br]` avoids a `mov` whenever `Add` is non-two-address!
                if op == IntBinOp::Add && d != ar && d != br && br != Gp::Rsp {
                    self.asm.lea(is64, d, Mem::indexed(ar, br, 1, 0));
                    self.gp_commit(dst_val, d);
                    return;
                }
                // Careful if `d == br` and `d != ar`!
                let (dest, rhs) = if d == br && d != ar {
                    if is_comm {
                        // Commutative: keep `br` in `d`, op with `ar`!
                        (d, ar)
                    } else {
                        // Non-commutative (`Sub`): move `br` to `SCRATCH_GP2`, then `ar -> d`.
                        self.asm.mov_rr(is64, SCRATCH_GP2, br);
                        self.asm.mov_rr(is64, d, ar);
                        (d, SCRATCH_GP2)
                    }
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    (d, br)
                };
                match op {
                    IntBinOp::Add => self.asm.add_rr(is64, dest, rhs),
                    IntBinOp::Sub => self.asm.sub_rr(is64, dest, rhs),
                    IntBinOp::Mul => self.asm.imul_rr(is64, dest, rhs),
                    IntBinOp::And => self.asm.and_rr(is64, dest, rhs),
                    IntBinOp::Or => self.asm.or_rr(is64, dest, rhs),
                    IntBinOp::Xor => self.asm.xor_rr(is64, dest, rhs),
                    _ => unreachable!(),
                }
                self.gp_commit(dst_val, dest);
                if op != IntBinOp::Mul {
                    self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
                }
            }
        }
    }

    fn emit_magic_div_rem_i32(&mut self, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        // Load `a` into `SCRATCH_GP1` (leaving original `a` untouched if in a real register!).
        let ar = self.gp_read(a, SCRATCH_GP1);
        if ar != SCRATCH_GP1 {
            self.asm.mov_rr(false, SCRATCH_GP1, ar);
        }
        let is_rem = matches!(op, IntBinOp::RemS | IntBinOp::RemU);
        match op {
            IntBinOp::DivU | IntBinOp::RemU => {
                let du = imm as u32;
                if du.is_power_of_two() {
                    if is_rem {
                        self.asm.and_ri(false, SCRATCH_GP1, (du - 1) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(false, d, SCRATCH_GP1);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    } else {
                        self.asm
                            .shr_imm(false, SCRATCH_GP1, du.trailing_zeros() as u8);
                    }
                } else {
                    let (magic, shift, add) = magic_u(32, u64::from(du));
                    self.asm.mov_ri32(SCRATCH_GP2, magic as u32);
                    if !add {
                        self.asm.imul_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.shr_imm(true, SCRATCH_GP1, (32 + shift) as u8);
                    } else {
                        self.asm.imul_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm.shr_imm(true, SCRATCH_GP2, 32);
                        self.asm.sub_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.shr_imm(false, SCRATCH_GP1, 1);
                        self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                        if shift > 1 {
                            self.asm.shr_imm(false, SCRATCH_GP1, (shift - 1) as u8);
                        }
                    }
                }
            }
            IntBinOp::DivS | IntBinOp::RemS => {
                if imm == i32::MIN {
                    if is_rem {
                        self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                        self.asm.cmp_ri(false, SCRATCH_GP2, i32::MIN);
                        self.asm.cmovcc(Cond::Ne, false, SCRATCH_GP1, SCRATCH_GP2);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(false, d, SCRATCH_GP1);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    } else {
                        self.asm.cmp_ri(false, SCRATCH_GP1, i32::MIN);
                        self.asm.setcc(Cond::E, SCRATCH_GP1);
                        self.asm.movzx_rr8(SCRATCH_GP1, SCRATCH_GP1);
                    }
                } else if imm.unsigned_abs().is_power_of_two() {
                    let k = imm.unsigned_abs().trailing_zeros() as u8;
                    self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                    if k > 1 {
                        self.asm.sar_imm(false, SCRATCH_GP2, k - 1);
                    }
                    self.asm.shr_imm(false, SCRATCH_GP2, 32 - k);
                    if is_rem {
                        self.asm.add_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm
                            .and_ri(false, SCRATCH_GP2, 0u32.wrapping_sub(1u32 << k) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(false, d, SCRATCH_GP1);
                        }
                        self.asm.sub_rr(false, d, SCRATCH_GP2);
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.sar_imm(false, SCRATCH_GP1, k);
                    if imm < 0 {
                        self.asm.neg(false, SCRATCH_GP1);
                    }
                } else {
                    let (magic, shift, add_sub) = super::magic_s(32, i64::from(imm));
                    self.asm.movsxd_rr(SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.mov_ri64(SCRATCH_GP2, magic as u64);
                    self.asm.imul_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.sar_imm(true, SCRATCH_GP2, 32);
                    if add_sub > 0 {
                        self.asm.add_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                    } else if add_sub < 0 {
                        self.asm.sub_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                    }
                    if shift > 0 {
                        self.asm.sar_imm(false, SCRATCH_GP2, shift as u8);
                    }
                    self.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.shr_imm(false, SCRATCH_GP1, 31);
                    self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                }
            }
            _ => unreachable!(),
        }
        if !is_rem {
            let d = self.gp_write_reg(dst_val);
            if d != SCRATCH_GP1 {
                self.asm.mov_rr(false, d, SCRATCH_GP1);
            }
            self.gp_commit(dst_val, d);
        } else {
            // `SCRATCH_GP1` holds `q`: compute `rem = a - q * imm`.
            self.emit_mul_imm(false, SCRATCH_GP1, SCRATCH_GP1, imm);
            let raw_d = self.gp_write_reg(dst_val);
            let out_reg = if raw_d == SCRATCH_GP1 {
                SCRATCH_GP2
            } else {
                raw_d
            };
            let ar = self.gp_read(a, out_reg);
            if out_reg != ar {
                self.asm.mov_rr(false, out_reg, ar);
            }
            self.asm.sub_rr(false, out_reg, SCRATCH_GP1);
            self.gp_commit(dst_val, out_reg);
        }
    }

    fn emit_magic_div_rem_i64(&mut self, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        // `regalloc` guarantees RAX & RDX are not live across non-power-of-two 64-bit constant div/rem.
        let is_rem = matches!(op, IntBinOp::RemS | IntBinOp::RemU);
        let d64 = if matches!(op, IntBinOp::DivU | IntBinOp::RemU) {
            u64::from(imm as u32)
        } else {
            i64::from(imm) as u64
        };
        let is_pow2 = if matches!(op, IntBinOp::DivU | IntBinOp::RemU) {
            d64.is_power_of_two()
        } else {
            i64::from(imm).unsigned_abs().is_power_of_two()
        };
        // Load original `a` into `SCRATCH_GP1` (and into `RAX` when needed).
        let ar = self.gp_read(a, SCRATCH_GP1);
        if ar != SCRATCH_GP1 {
            self.asm.mov_rr(true, SCRATCH_GP1, ar);
        }
        // `mul`/`imul1` overwrite BOTH `Rax` and `Rdx`; if `a` dies here in `Rax`/`Rdx`, preserve
        // original `a` in unallocated `SCRATCH_FP1` (`Xmm15`) so `rem = a - q * imm` reads original `a`.
        let saved_a_in_fp = is_rem && !is_pow2 && matches!(self.loc(a), Loc::Gp(Gp::Rax | Gp::Rdx));
        if saved_a_in_fp {
            self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP1);
        }
        match op {
            IntBinOp::DivU | IntBinOp::RemU => {
                if d64.is_power_of_two() {
                    if is_rem {
                        self.asm.and_ri(true, SCRATCH_GP1, (d64 - 1) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(true, d, SCRATCH_GP1);
                        }
                        self.gp_commit(dst_val, d);
                        return;
                    } else {
                        self.asm
                            .shr_imm(true, SCRATCH_GP1, d64.trailing_zeros() as u8);
                    }
                } else {
                    let (magic, shift, add) = magic_u(64, d64);
                    self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
                    self.asm.mov_ri64(SCRATCH_GP2, magic);
                    self.asm.mul_r(true, SCRATCH_GP2); // RDX = mulhi_u(n, magic)
                    if !add {
                        self.asm.mov_rr(true, SCRATCH_GP1, Gp::Rdx);
                        if shift > 0 {
                            self.asm.shr_imm(true, SCRATCH_GP1, shift as u8);
                        }
                    } else {
                        // t = RDX, n = SCRATCH_GP1 -> (((n - t) >> 1) + t) >> (shift - 1)
                        self.asm.sub_rr(true, SCRATCH_GP1, Gp::Rdx);
                        self.asm.shr_imm(true, SCRATCH_GP1, 1);
                        self.asm.add_rr(true, SCRATCH_GP1, Gp::Rdx);
                        if shift > 1 {
                            self.asm.shr_imm(true, SCRATCH_GP1, (shift - 1) as u8);
                        }
                    }
                }
            }
            IntBinOp::DivS | IntBinOp::RemS => {
                let ds = i64::from(imm);
                if ds.unsigned_abs().is_power_of_two() {
                    let k = ds.unsigned_abs().trailing_zeros() as u8;
                    self.asm.mov_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    if k > 1 {
                        self.asm.sar_imm(true, SCRATCH_GP2, k - 1);
                    }
                    self.asm.shr_imm(true, SCRATCH_GP2, 64 - k);
                    if is_rem {
                        // `r = a - ((a + bias) & -(2^k))` (valid for all `k in 1..=31`; zero `imul`, zero `RAX`/`RDX` clobber).
                        self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        self.asm
                            .and_ri(true, SCRATCH_GP2, 0u32.wrapping_sub(1u32 << k) as i32);
                        let d = self.gp_write_reg(dst_val);
                        if d != SCRATCH_GP1 {
                            self.asm.mov_rr(true, d, SCRATCH_GP1);
                        }
                        self.asm.sub_rr(true, d, SCRATCH_GP2);
                        self.gp_commit(dst_val, d);
                        return;
                    }
                    self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.sar_imm(true, SCRATCH_GP1, k);
                    if ds < 0 {
                        self.asm.neg(true, SCRATCH_GP1);
                    }
                } else {
                    let (magic, shift, add_sub) = super::magic_s(64, ds);
                    self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
                    self.asm.mov_ri64(SCRATCH_GP2, magic as u64);
                    self.asm.imul1_r(true, SCRATCH_GP2); // RDX = mulhi_s(n, magic)
                    if add_sub > 0 {
                        self.asm.add_rr(true, Gp::Rdx, SCRATCH_GP1);
                    } else if add_sub < 0 {
                        self.asm.sub_rr(true, Gp::Rdx, SCRATCH_GP1);
                    }
                    if shift > 0 {
                        self.asm.sar_imm(true, Gp::Rdx, shift as u8);
                    }
                    self.asm.mov_rr(true, SCRATCH_GP1, Gp::Rdx);
                    self.asm.shr_imm(true, SCRATCH_GP1, 63);
                    self.asm.add_rr(true, SCRATCH_GP1, Gp::Rdx);
                }
            }
            _ => unreachable!(),
        }
        if !is_rem {
            let d = self.gp_write_reg(dst_val);
            if d != SCRATCH_GP1 {
                self.asm.mov_rr(true, d, SCRATCH_GP1);
            }
            self.gp_commit(dst_val, d);
        } else {
            self.emit_mul_imm(true, SCRATCH_GP1, SCRATCH_GP1, imm);
            let raw_d = self.gp_write_reg(dst_val);
            let out_reg = if raw_d == SCRATCH_GP1 {
                SCRATCH_GP2
            } else {
                raw_d
            };
            if saved_a_in_fp {
                self.asm.movq_rx(out_reg, SCRATCH_FP1);
            } else {
                let ar = self.gp_read(a, out_reg);
                if out_reg != ar {
                    self.asm.mov_rr(true, out_reg, ar);
                }
            }
            self.asm.sub_rr(true, out_reg, SCRATCH_GP1);
            self.gp_commit(dst_val, out_reg);
        }
    }

    /// Strength-reduces small constant integer multiplies to 1–2 cycle ALU (`lea`/`shl`/`add`/`sub`)
    /// sequences, relieving single-port integer multiplier pressure without ever clobbering live regs.
    /// Precondition: `d != SCRATCH_GP2 && ar != SCRATCH_GP2`.
    fn emit_mul_imm(&mut self, is64: bool, d: Gp, ar: Gp, imm: i32) {
        if ar != Gp::Rsp {
            match imm {
                3 | 5 | 9 => {
                    self.asm
                        .lea(is64, d, Mem::indexed(ar, ar, (imm - 1) as u8, 0));
                    return;
                }
                6 | 10 | 18 => {
                    let base = imm >> 1;
                    self.asm
                        .lea(is64, d, Mem::indexed(ar, ar, (base - 1) as u8, 0));
                    self.asm.add_rr(is64, d, d);
                    return;
                }
                12 | 20 | 24 | 36 | 40 | 48 | 72 => {
                    let shift = imm.trailing_zeros() as u8;
                    let base = imm >> shift;
                    self.asm
                        .lea(is64, d, Mem::indexed(ar, ar, (base - 1) as u8, 0));
                    self.asm.shl_imm(is64, d, shift);
                    return;
                }
                15 | 25 | 27 | 45 | 81 => {
                    let (f1, f2): (u8, u8) = match imm {
                        15 => (3, 5),
                        25 => (5, 5),
                        27 => (3, 9),
                        45 => (5, 9),
                        81 => (9, 9),
                        _ => unreachable!(),
                    };
                    self.asm.lea(is64, d, Mem::indexed(ar, ar, f1 - 1, 0));
                    if d != Gp::Rsp {
                        self.asm.lea(is64, d, Mem::indexed(d, d, f2 - 1, 0));
                        return;
                    }
                }
                7 | 31 | 63 => {
                    debug_assert!(d != SCRATCH_GP2 && ar != SCRATCH_GP2);
                    let k = (imm + 1).trailing_zeros() as u8;
                    if d == ar {
                        self.asm.mov_rr(is64, SCRATCH_GP2, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.sub_rr(is64, d, SCRATCH_GP2);
                    } else {
                        self.asm.mov_rr(is64, d, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.sub_rr(is64, d, ar);
                    }
                    return;
                }
                17 | 33 | 65 => {
                    debug_assert!(d != SCRATCH_GP2 && ar != SCRATCH_GP2);
                    let k = (imm - 1).trailing_zeros() as u8;
                    if d == ar {
                        self.asm.mov_rr(is64, SCRATCH_GP2, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.add_rr(is64, d, SCRATCH_GP2);
                    } else {
                        self.asm.mov_rr(is64, d, ar);
                        self.asm.shl_imm(is64, d, k);
                        self.asm.add_rr(is64, d, ar);
                    }
                    return;
                }
                _ => {}
            }
        }
        self.asm.imul_rri(is64, d, ar, imm);
    }

    fn emit_int_bin_imm(&mut self, is64: bool, op: IntBinOp, dst_val: Val, a: Val, imm: i32) {
        if matches!(
            op,
            IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
        ) {
            if is64 {
                self.emit_magic_div_rem_i64(op, dst_val, a, imm);
            } else {
                self.emit_magic_div_rem_i32(op, dst_val, a, imm);
            }
            return;
        }
        let ar = self.gp_read(a, SCRATCH_GP1);
        let d = self.gp_write_reg(dst_val);
        let mut sets_zf = false;
        match op {
            IntBinOp::Add => {
                if d != ar {
                    self.asm.lea(is64, d, Mem::base_disp(ar, imm));
                } else {
                    self.asm.add_ri(is64, d, imm);
                    sets_zf = true;
                }
            }
            IntBinOp::Sub => {
                if d != ar {
                    if let Some(neg) = imm.checked_neg() {
                        self.asm.lea(is64, d, Mem::base_disp(ar, neg));
                    } else {
                        self.asm.mov_rr(is64, d, ar);
                        self.asm.sub_ri(is64, d, imm);
                        sets_zf = true;
                    }
                } else {
                    self.asm.sub_ri(is64, d, imm);
                    sets_zf = true;
                }
            }
            IntBinOp::Mul => {
                self.emit_mul_imm(is64, d, ar, imm);
            }
            IntBinOp::And => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.and_ri(is64, d, imm);
                sets_zf = true;
            }
            IntBinOp::Or => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.or_ri(is64, d, imm);
                sets_zf = true;
            }
            IntBinOp::Xor => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.xor_ri(is64, d, imm);
                sets_zf = true;
            }
            IntBinOp::Shl => {
                if imm == 1 && d != ar && ar != Gp::Rsp {
                    self.asm.lea(is64, d, Mem::indexed(ar, ar, 1, 0));
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.shl_imm(is64, d, imm as u8);
                }
            }
            IntBinOp::ShrS => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.sar_imm(is64, d, imm as u8);
            }
            IntBinOp::ShrU => {
                if d != ar {
                    self.asm.mov_rr(is64, d, ar);
                }
                self.asm.shr_imm(is64, d, imm as u8);
            }
            IntBinOp::Rotl => {
                if self.isa.has_bmi2 && d != ar {
                    let w: u8 = if is64 { 64 } else { 32 };
                    let r = w.wrapping_sub((imm as u8) & (w - 1)) & (w - 1);
                    self.asm.rorx(is64, d, ar, r);
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.rol_imm(is64, d, imm as u8);
                }
            }
            IntBinOp::Rotr => {
                if self.isa.has_bmi2 && d != ar {
                    self.asm.rorx(is64, d, ar, imm as u8);
                } else {
                    if d != ar {
                        self.asm.mov_rr(is64, d, ar);
                    }
                    self.asm.ror_imm(is64, d, imm as u8);
                }
            }
            _ => unreachable!("unexpected imm binop {op:?}"),
        }
        self.gp_commit(dst_val, d);
        if sets_zf {
            self.live_flags = Some(LiveFlags::IntZero { is64, val: dst_val });
        }
    }

    fn emit_float_cmp(&mut self, is64: bool, op: CmpOp, dst_val: Val, a: Val, b: Val) {
        let d = self.gp_write_reg(dst_val);
        match op {
            CmpOp::Eq => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                if a == b {
                    if is64 {
                        self.asm.ucomisd(ar, ar);
                    } else {
                        self.asm.ucomiss(ar, ar);
                    }
                    self.asm.setcc(Cond::Np, d);
                    self.asm.movzx_rr8(d, d);
                } else {
                    self.emit_ucomi_rhs(is64, ar, b);
                    self.asm.setcc(Cond::E, SCRATCH_GP1);
                    self.asm.setcc(Cond::Np, SCRATCH_GP2);
                    self.asm.and_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.movzx_rr8(d, SCRATCH_GP1);
                }
            }
            CmpOp::Ne => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                if a == b {
                    if is64 {
                        self.asm.ucomisd(ar, ar);
                    } else {
                        self.asm.ucomiss(ar, ar);
                    }
                    self.asm.setcc(Cond::P, d);
                    self.asm.movzx_rr8(d, d);
                } else {
                    self.emit_ucomi_rhs(is64, ar, b);
                    self.asm.setcc(Cond::Ne, SCRATCH_GP1);
                    self.asm.setcc(Cond::P, SCRATCH_GP2);
                    self.asm.or_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.movzx_rr8(d, SCRATCH_GP1);
                }
            }
            CmpOp::GtS => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, ar, b);
                self.asm.setcc(Cond::A, d);
                self.asm.movzx_rr8(d, d);
            }
            CmpOp::GeS => {
                let ar = self.fp_read(a, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, ar, b);
                self.asm.setcc(Cond::Ae, d);
                self.asm.movzx_rr8(d, d);
            }
            CmpOp::LtS => {
                let br = self.fp_read(b, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, br, a);
                self.asm.setcc(Cond::A, d);
                self.asm.movzx_rr8(d, d);
            }
            CmpOp::LeS => {
                let br = self.fp_read(b, SCRATCH_FP1);
                self.emit_ucomi_rhs(is64, br, a);
                self.asm.setcc(Cond::Ae, d);
                self.asm.movzx_rr8(d, d);
            }
            _ => unreachable!("invalid float cmp {op:?}"),
        }
        self.gp_commit(dst_val, d);
    }

    fn emit_float_minmax(&mut self, is64: bool, is_max: bool, dst_val: Val, a: Val, b: Val) {
        let ar = self.fp_read(a, SCRATCH_FP1);
        let br = self.fp_read(b, SCRATCH_FP2);
        let d = self.fp_write_reg(dst_val);
        let rhs = if d == br && d != ar {
            self.asm.movaps_rr(SCRATCH_FP2, br);
            self.asm.movaps_rr(d, ar);
            SCRATCH_FP2
        } else {
            if d != ar {
                self.asm.movaps_rr(d, ar);
            }
            br
        };
        let lbl_nan = self.asm.new_label();
        let lbl_eq = self.asm.new_label();
        let lbl_done = self.asm.new_label();
        if is64 {
            self.asm.ucomisd(d, rhs);
        } else {
            self.asm.ucomiss(d, rhs);
        }
        self.asm.jcc(Cond::P, lbl_nan);
        self.asm.jcc(Cond::E, lbl_eq);
        match (is64, is_max) {
            (false, false) => self.asm.minss(d, rhs),
            (false, true) => self.asm.maxss(d, rhs),
            (true, false) => self.asm.minsd(d, rhs),
            (true, true) => self.asm.maxsd(d, rhs),
        }
        self.asm.jmp(lbl_done);
        self.asm.bind(lbl_eq);
        // For equal values (notably -0.0 vs +0.0): min uses OR (sign bit 1 wins), max uses AND (sign bit 0 wins).
        if is_max {
            self.asm.andps(d, rhs);
        } else {
            self.asm.orps(d, rhs);
        }
        self.asm.jmp(lbl_done);
        self.asm.bind(lbl_nan);
        if is64 {
            self.asm.movsd_rip(d, RelocTarget::Rodata(self.ro.f64_qnan));
        } else {
            self.asm.movss_rip(d, RelocTarget::Rodata(self.ro.f32_qnan));
        }
        self.asm.bind(lbl_done);
        self.fp_commit(dst_val, d);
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
            }
            Op::ConstI32(c) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_ri32(d, c as u32);
                self.gp_commit(r, d);
            }
            Op::ConstI64(c) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_ri64(d, c as u64);
                self.gp_commit(r, d);
            }
            Op::ConstF32(bits) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    return Ok(());
                }
                let d = self.fp_write_reg(r);
                if bits == 0 {
                    self.asm.xorps(d, d);
                } else {
                    let loff = self.asm.intern_f32(bits);
                    self.asm.movss_rip(d, RelocTarget::LocalRodata(loff));
                }
                self.fp_commit(r, d);
            }
            Op::ConstF64(bits) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::Remat(_)) {
                    return Ok(());
                }
                let d = self.fp_write_reg(r);
                if bits == 0 {
                    self.asm.xorps(d, d);
                } else {
                    let loff = self.asm.intern_f64(bits);
                    self.asm.movsd_rip(d, RelocTarget::LocalRodata(loff));
                }
                self.fp_commit(r, d);
            }
            Op::ConstV128(idx) => {
                let r = res.unwrap();
                let bytes = self.ir.v128_consts[idx as usize];
                let d = self.fp_write_reg(r);
                if bytes == [0u8; 16] {
                    self.asm.xorps(d, d);
                } else {
                    let loff = self.asm.add_local_rodata(16, &bytes);
                    self.asm.movdqu_rip(d, RelocTarget::LocalRodata(loff));
                }
                self.fp_commit(r, d);
            }
            Op::I32Eqz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.test_rr(false, ar, ar);
                self.asm.setcc(Cond::E, d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I64Eqz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.test_rr(true, ar, ar);
                self.asm.setcc(Cond::E, d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I32Clz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.lzcnt(false, d, ar);
                } else {
                    // Branchless portable CLZ32: `bsr` sets ZF=1 iff src==0; `63 ^ 31 == 32`.
                    self.asm.mov_ri32(SCRATCH_GP2, 63);
                    self.asm.bsr(false, d, ar);
                    self.asm.cmovcc(Cond::E, false, d, SCRATCH_GP2);
                    self.asm.xor_ri(false, d, 31);
                }
                self.gp_commit(r, d);
            }
            Op::I32Ctz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.tzcnt(false, d, ar);
                } else {
                    self.asm.mov_ri32(SCRATCH_GP2, 32);
                    self.asm.bsf(false, d, ar);
                    self.asm.cmovcc(Cond::E, false, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
            }
            Op::I32Popcnt(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.popcnt(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Clz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.lzcnt(true, d, ar);
                } else {
                    // Branchless portable CLZ64: `127 ^ 63 == 64`.
                    self.asm.mov_ri32(SCRATCH_GP2, 127);
                    self.asm.bsr(true, d, ar);
                    self.asm.cmovcc(Cond::E, true, d, SCRATCH_GP2);
                    self.asm.xor_ri(true, d, 63);
                }
                self.gp_commit(r, d);
            }
            Op::I64Ctz(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if self.isa.has_abm_bmi1 {
                    self.asm.tzcnt(true, d, ar);
                } else {
                    self.asm.mov_ri32(SCRATCH_GP2, 64);
                    self.asm.bsf(true, d, ar);
                    self.asm.cmovcc(Cond::E, true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
            }
            Op::I64Popcnt(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.popcnt(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32WrapI64(a) | Op::I64ExtendI32U(a) => {
                // Both zero-extend the low 32 bits into the 64-bit register.
                // Elide `movl %r, %r` completely when `a` is already proven upper-32-zero in `d`!
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                if !(d == ar && self.is_upper32_zero(a)) {
                    self.asm.mov_rr(false, d, ar);
                }
                self.gp_commit(r, d);
            }
            Op::I64ExtendI32S(a) | Op::I64Extend32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsxd_rr(d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Extend8S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr8(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Extend16S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr16(false, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Extend8S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr8(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I64Extend16S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.movsx_rr16(true, d, ar);
                self.gp_commit(r, d);
            }
            Op::I32Bin(bop, a, b) => self.emit_int_bin(false, bop, res.unwrap(), a, b),
            Op::I64Bin(bop, a, b) => self.emit_int_bin(true, bop, res.unwrap(), a, b),
            Op::I32BinImm(bop, a, imm) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::RematAddr { .. }) {
                    self.live_flags = prev_flags;
                    return Ok(());
                }
                self.emit_int_bin_imm(false, bop, r, a, imm);
            }
            Op::I64BinImm(bop, a, imm) => {
                let r = res.unwrap();
                if matches!(self.loc(r), Loc::RematAddr { .. }) {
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
                let br = self.gp_read(base, SCRATCH_GP1);
                let ir = self.gp_read(idx, SCRATCH_GP2);
                let d = self.gp_write_reg(r);
                self.asm
                    .lea(is64, d, Mem::indexed(br, ir, 1u8 << shift, disp));
                self.gp_commit(r, d);
            }
            Op::I32Cmp(cop, a, b) => {
                let r = res.unwrap();
                self.emit_cmp_vals(false, a, b);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I32CmpImm(cop, a, imm) => {
                let r = res.unwrap();
                self.emit_cmp_imm(false, a, imm);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I64Cmp(cop, a, b) => {
                let r = res.unwrap();
                self.emit_cmp_vals(true, a, b);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::I64CmpImm(cop, a, imm) => {
                let r = res.unwrap();
                self.emit_cmp_imm(true, a, imm);
                let d = self.gp_write_reg(r);
                self.asm.setcc(cmp_to_cond(cop), d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::F32Cmp(cop, a, b) => self.emit_float_cmp(false, cop, res.unwrap(), a, b),
            Op::F64Cmp(cop, a, b) => self.emit_float_cmp(true, cop, res.unwrap(), a, b),
            Op::F32Un(uop, a) => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    uop,
                    FloatUnOp::Nearest | FloatUnOp::Floor | FloatUnOp::Ceil | FloatUnOp::Trunc
                );
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                match uop {
                    FloatUnOp::Abs => {
                        self.asm.movaps_rr(d, ar);
                        self.asm
                            .xmm_rip_op(None, 0x54, d, RelocTarget::Rodata(self.ro.f32_abs));
                    }
                    FloatUnOp::Neg => {
                        self.asm.movaps_rr(d, ar);
                        self.asm
                            .xmm_rip_op(None, 0x57, d, RelocTarget::Rodata(self.ro.f32_neg));
                    }
                    FloatUnOp::Nearest => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x08);
                    }
                    FloatUnOp::Floor => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x09);
                    }
                    FloatUnOp::Ceil => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x0a);
                    }
                    FloatUnOp::Trunc => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundss(d, ar, 0x0b);
                    }
                    FloatUnOp::Sqrt => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.sqrtss(d, ar);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::F64Un(uop, a) => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    uop,
                    FloatUnOp::Nearest | FloatUnOp::Floor | FloatUnOp::Ceil | FloatUnOp::Trunc
                );
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                match uop {
                    FloatUnOp::Abs => {
                        self.asm.movaps_rr(d, ar);
                        self.asm.xmm_rip_op(
                            Some(0x66),
                            0x54,
                            d,
                            RelocTarget::Rodata(self.ro.f64_abs),
                        );
                    }
                    FloatUnOp::Neg => {
                        self.asm.movaps_rr(d, ar);
                        self.asm.xmm_rip_op(
                            Some(0x66),
                            0x57,
                            d,
                            RelocTarget::Rodata(self.ro.f64_neg),
                        );
                    }
                    FloatUnOp::Nearest => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x08);
                    }
                    FloatUnOp::Floor => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x09);
                    }
                    FloatUnOp::Ceil => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x0a);
                    }
                    FloatUnOp::Trunc => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.roundsd(d, ar, 0x0b);
                    }
                    FloatUnOp::Sqrt => {
                        if d != ar {
                            self.asm.xorps(d, d);
                        }
                        self.asm.sqrtsd(d, ar);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::F32Bin(bop, a, b) => match bop {
                FloatBinOp::Min => self.emit_float_minmax(false, false, res.unwrap(), a, b),
                FloatBinOp::Max => self.emit_float_minmax(false, true, res.unwrap(), a, b),
                FloatBinOp::Copysign => {
                    let r = res.unwrap();
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    // Preserve `br` sign bit in `SCRATCH_FP2`, mag of `ar` in `SCRATCH_FP1`, then OR.
                    self.asm.movaps_rr(SCRATCH_FP2, br);
                    self.asm.xmm_rip_op(
                        None,
                        0x54,
                        SCRATCH_FP2,
                        RelocTarget::Rodata(self.ro.f32_neg),
                    );
                    self.asm.movaps_rr(SCRATCH_FP1, ar);
                    self.asm.xmm_rip_op(
                        None,
                        0x54,
                        SCRATCH_FP1,
                        RelocTarget::Rodata(self.ro.f32_abs),
                    );
                    self.asm.orps(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.movaps_rr(d, SCRATCH_FP1);
                    self.fp_commit(r, d);
                }
                _ => {
                    let r = res.unwrap();
                    let d = self.fp_write_reg(r);
                    let is_comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                    let sse_op = match bop {
                        FloatBinOp::Add => 0x58u8,
                        FloatBinOp::Sub => 0x5cu8,
                        FloatBinOp::Mul => 0x59u8,
                        FloatBinOp::Div => 0x5eu8,
                        _ => unreachable!(),
                    };
                    // Fold spilled stack RHS (or commutative LHS) and RIP-relative non-zero FP constants!
                    match (self.loc(a), self.loc(b)) {
                        (_, Loc::Spill(boff)) => {
                            let m = Mem::base_disp(Gp::Rsp, boff);
                            if self.isa.has_avx2 {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddss_xxm(d, ar, m),
                                    FloatBinOp::Sub => self.asm.vsubss_xxm(d, ar, m),
                                    FloatBinOp::Mul => self.asm.vmulss_xxm(d, ar, m),
                                    FloatBinOp::Div => self.asm.vdivss_xxm(d, ar, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                let ar = self.fp_read(a, d);
                                self.asm.movaps_rr(d, ar);
                                match bop {
                                    FloatBinOp::Add => self.asm.addss_xm(d, m),
                                    FloatBinOp::Sub => self.asm.subss_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulss_xm(d, m),
                                    FloatBinOp::Div => self.asm.divss_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Spill(aoff), Loc::Xmm(bx)) if is_comm => {
                            let m = Mem::base_disp(Gp::Rsp, aoff);
                            if self.isa.has_avx2 {
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddss_xxm(d, bx, m),
                                    FloatBinOp::Mul => self.asm.vmulss_xxm(d, bx, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                self.asm.movaps_rr(d, bx);
                                match bop {
                                    FloatBinOp::Add => self.asm.addss_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulss_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (_, Loc::Remat(RematConst::F32(bits))) if bits != 0 => {
                            let ar = self.fp_read(a, d);
                            self.asm.movaps_rr(d, ar);
                            let loff = self.asm.intern_f32(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf3),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Remat(RematConst::F32(bits)), Loc::Xmm(bx))
                            if is_comm && bits != 0 =>
                        {
                            self.asm.movaps_rr(d, bx);
                            let loff = self.asm.intern_f32(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf3),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        _ => {}
                    }
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    if self.isa.has_avx2 {
                        match bop {
                            FloatBinOp::Add => self.asm.vaddss_xxx(d, ar, br),
                            FloatBinOp::Sub => self.asm.vsubss_xxx(d, ar, br),
                            FloatBinOp::Mul => self.asm.vmulss_xxx(d, ar, br),
                            FloatBinOp::Div => self.asm.vdivss_xxx(d, ar, br),
                            _ => unreachable!(),
                        }
                        self.fp_commit(r, d);
                        return Ok(());
                    }
                    let (dest, rhs) = if d == br && d != ar {
                        if is_comm {
                            (d, ar)
                        } else {
                            self.asm.movaps_rr(SCRATCH_FP2, br);
                            self.asm.movaps_rr(d, ar);
                            (d, SCRATCH_FP2)
                        }
                    } else {
                        self.asm.movaps_rr(d, ar);
                        (d, br)
                    };
                    match bop {
                        FloatBinOp::Add => self.asm.addss(dest, rhs),
                        FloatBinOp::Sub => self.asm.subss(dest, rhs),
                        FloatBinOp::Mul => self.asm.mulss(dest, rhs),
                        FloatBinOp::Div => self.asm.divss(dest, rhs),
                        _ => unreachable!(),
                    }
                    self.fp_commit(r, dest);
                }
            },
            Op::F64Bin(bop, a, b) => match bop {
                FloatBinOp::Min => self.emit_float_minmax(true, false, res.unwrap(), a, b),
                FloatBinOp::Max => self.emit_float_minmax(true, true, res.unwrap(), a, b),
                FloatBinOp::Copysign => {
                    let r = res.unwrap();
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    self.asm.movaps_rr(SCRATCH_FP2, br);
                    self.asm.xmm_rip_op(
                        Some(0x66),
                        0x54,
                        SCRATCH_FP2,
                        RelocTarget::Rodata(self.ro.f64_neg),
                    );
                    self.asm.movaps_rr(SCRATCH_FP1, ar);
                    self.asm.xmm_rip_op(
                        Some(0x66),
                        0x54,
                        SCRATCH_FP1,
                        RelocTarget::Rodata(self.ro.f64_abs),
                    );
                    self.asm.orps(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.movaps_rr(d, SCRATCH_FP1);
                    self.fp_commit(r, d);
                }
                _ => {
                    let r = res.unwrap();
                    let d = self.fp_write_reg(r);
                    let is_comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                    let sse_op = match bop {
                        FloatBinOp::Add => 0x58u8,
                        FloatBinOp::Sub => 0x5cu8,
                        FloatBinOp::Mul => 0x59u8,
                        FloatBinOp::Div => 0x5eu8,
                        _ => unreachable!(),
                    };
                    match (self.loc(a), self.loc(b)) {
                        (_, Loc::Spill(boff)) => {
                            let m = Mem::base_disp(Gp::Rsp, boff);
                            if self.isa.has_avx2 {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddsd_xxm(d, ar, m),
                                    FloatBinOp::Sub => self.asm.vsubsd_xxm(d, ar, m),
                                    FloatBinOp::Mul => self.asm.vmulsd_xxm(d, ar, m),
                                    FloatBinOp::Div => self.asm.vdivsd_xxm(d, ar, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                let ar = self.fp_read(a, d);
                                self.asm.movaps_rr(d, ar);
                                match bop {
                                    FloatBinOp::Add => self.asm.addsd_xm(d, m),
                                    FloatBinOp::Sub => self.asm.subsd_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulsd_xm(d, m),
                                    FloatBinOp::Div => self.asm.divsd_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Spill(aoff), Loc::Xmm(bx)) if is_comm => {
                            let m = Mem::base_disp(Gp::Rsp, aoff);
                            if self.isa.has_avx2 {
                                match bop {
                                    FloatBinOp::Add => self.asm.vaddsd_xxm(d, bx, m),
                                    FloatBinOp::Mul => self.asm.vmulsd_xxm(d, bx, m),
                                    _ => unreachable!(),
                                }
                            } else {
                                self.asm.movaps_rr(d, bx);
                                match bop {
                                    FloatBinOp::Add => self.asm.addsd_xm(d, m),
                                    FloatBinOp::Mul => self.asm.mulsd_xm(d, m),
                                    _ => unreachable!(),
                                }
                            }
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (_, Loc::Remat(RematConst::F64(bits))) if bits != 0 => {
                            let ar = self.fp_read(a, d);
                            self.asm.movaps_rr(d, ar);
                            let loff = self.asm.intern_f64(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf2),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        (Loc::Remat(RematConst::F64(bits)), Loc::Xmm(bx))
                            if is_comm && bits != 0 =>
                        {
                            self.asm.movaps_rr(d, bx);
                            let loff = self.asm.intern_f64(bits);
                            self.asm.xmm_rip_op(
                                Some(0xf2),
                                sse_op,
                                d,
                                RelocTarget::LocalRodata(loff),
                            );
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                        _ => {}
                    }
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    if self.isa.has_avx2 {
                        match bop {
                            FloatBinOp::Add => self.asm.vaddsd_xxx(d, ar, br),
                            FloatBinOp::Sub => self.asm.vsubsd_xxx(d, ar, br),
                            FloatBinOp::Mul => self.asm.vmulsd_xxx(d, ar, br),
                            FloatBinOp::Div => self.asm.vdivsd_xxx(d, ar, br),
                            _ => unreachable!(),
                        }
                        self.fp_commit(r, d);
                        return Ok(());
                    }
                    let (dest, rhs) = if d == br && d != ar {
                        if is_comm {
                            (d, ar)
                        } else {
                            self.asm.movaps_rr(SCRATCH_FP2, br);
                            self.asm.movaps_rr(d, ar);
                            (d, SCRATCH_FP2)
                        }
                    } else {
                        self.asm.movaps_rr(d, ar);
                        (d, br)
                    };
                    match bop {
                        FloatBinOp::Add => self.asm.addsd(dest, rhs),
                        FloatBinOp::Sub => self.asm.subsd(dest, rhs),
                        FloatBinOp::Mul => self.asm.mulsd(dest, rhs),
                        FloatBinOp::Div => self.asm.divsd(dest, rhs),
                        _ => unreachable!(),
                    }
                    self.fp_commit(r, dest);
                }
            },
            Op::F32DemoteF64(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.fp_write_reg(r);
                if d != ar {
                    self.asm.xorps(d, d);
                }
                self.asm.cvtsd2ss(d, ar);
                self.fp_commit(r, d);
            }
            Op::F64PromoteF32(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.fp_write_reg(r);
                if d != ar {
                    self.asm.xorps(d, d);
                }
                self.asm.cvtss2sd(d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2ss(false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI32U(a) => {
                // `I32` values are zero-extended to 64-bit, so 64-bit signed cvt is exact for u32!
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2ss(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI64S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2ss(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F32ConvertI64U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                let lbl_hi = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.xorps(d, d);
                self.asm.test_rr(true, ar, ar);
                self.asm.jcc(Cond::S, lbl_hi);
                self.asm.cvtsi2ss(true, d, ar);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_hi);
                // Capture original bit 0 in `SCRATCH_GP2` BEFORE shifting `SCRATCH_GP1` (which may alias `ar` when spilled!).
                self.asm.mov_rr(true, SCRATCH_GP2, ar);
                self.asm.and_ri(false, SCRATCH_GP2, 1);
                self.asm.mov_rr(true, SCRATCH_GP1, ar);
                self.asm.shr_imm(true, SCRATCH_GP1, 1);
                self.asm.or_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.cvtsi2ss(true, d, SCRATCH_GP1);
                self.asm.addss(d, d);
                self.asm.bind(lbl_done);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI32S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2sd(false, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI32U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2sd(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI64S(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.xorps(d, d);
                self.asm.cvtsi2sd(true, d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ConvertI64U(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                let lbl_hi = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.xorps(d, d);
                self.asm.test_rr(true, ar, ar);
                self.asm.jcc(Cond::S, lbl_hi);
                self.asm.cvtsi2sd(true, d, ar);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_hi);
                // Capture original bit 0 in `SCRATCH_GP2` BEFORE shifting `SCRATCH_GP1` (which may alias `ar` when spilled!).
                self.asm.mov_rr(true, SCRATCH_GP2, ar);
                self.asm.and_ri(false, SCRATCH_GP2, 1);
                self.asm.mov_rr(true, SCRATCH_GP1, ar);
                self.asm.shr_imm(true, SCRATCH_GP1, 1);
                self.asm.or_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.cvtsi2sd(true, d, SCRATCH_GP1);
                self.asm.addsd(d, d);
                self.asm.bind(lbl_done);
                self.fp_commit(r, d);
            }
            Op::I32ReinterpretF32(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.gp_write_reg(r);
                self.asm.movd_rx(d, ar);
                self.gp_commit(r, d);
            }
            Op::I64ReinterpretF64(a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                let d = self.gp_write_reg(r);
                self.asm.movq_rx(d, ar);
                self.gp_commit(r, d);
            }
            Op::F32ReinterpretI32(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.movd_xr(d, ar);
                self.fp_commit(r, d);
            }
            Op::F64ReinterpretI64(a) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let d = self.fp_write_reg(r);
                self.asm.movq_xr(d, ar);
                self.fp_commit(r, d);
            }
            Op::Trunc(top, a) => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SCRATCH_FP1);
                self.asm.movaps_rr(SCRATCH_FP1, ar);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_TRUNC_BASE + top as u32));
                if top.can_trap() {
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
                }
                self.gp_commit(r, Gp::Rax);
            }
            Op::Select { cond, a, b } => {
                let r = res.unwrap();
                let ty = self.ty(r);
                let cond_in_gp = matches!(self.loc(cond), Loc::Gp(_));
                let cond_flags_live = cond_in_gp
                    && prev_flags
                        == Some(LiveFlags::IntRI {
                            is64: false,
                            a: cond,
                            imm: 0,
                        });
                let cr = self.gp_read(cond, SCRATCH_GP2);
                if ty.is_fp() {
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    let lbl_use_a = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    if !cond_flags_live {
                        self.asm.test_rr(false, cr, cr);
                    }
                    self.asm.jcc(Cond::Ne, lbl_use_a);
                    self.asm.movaps_rr(d, br);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_use_a);
                    self.asm.movaps_rr(d, ar);
                    self.asm.bind(lbl_done);
                    self.fp_commit(r, d);
                    if cond_in_gp {
                        self.live_flags = Some(LiveFlags::IntRI {
                            is64: false,
                            a: cond,
                            imm: 0,
                        });
                    }
                } else {
                    let is64 = ty == Ty::I64;
                    let d = self.gp_write_reg(r);
                    let preserve_cond_flags = cond_in_gp && self.loc(r) != Loc::Gp(cr);
                    // Branchless `cmovcc` for ALL GP `Select`s (register, spill, or rematerialized const).
                    // Avoids emitting a taken branch inside hot inner loops (e.g. `i != 0 ? i - 1 : 0`).
                    if cr != SCRATCH_GP2 {
                        let a_is_zero = matches!(
                            self.loc(a),
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                        );
                        let b_is_zero = matches!(
                            self.loc(b),
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                        );
                        if self.loc(a) == Loc::Gp(d) && b_is_zero {
                            if cond_flags_live {
                                self.asm.mov_ri32_preserve_flags(SCRATCH_GP2, 0);
                            } else {
                                self.asm.xor_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                                self.asm.test_rr(false, cr, cr);
                            }
                            self.asm.cmovcc(Cond::E, is64, d, SCRATCH_GP2);
                            self.gp_commit(r, d);
                            if preserve_cond_flags {
                                self.live_flags = Some(LiveFlags::IntRI {
                                    is64: false,
                                    a: cond,
                                    imm: 0,
                                });
                            }
                            return Ok(());
                        }
                        if self.loc(b) == Loc::Gp(d) && a_is_zero {
                            if cond_flags_live {
                                self.asm.mov_ri32_preserve_flags(SCRATCH_GP2, 0);
                            } else {
                                self.asm.xor_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                                self.asm.test_rr(false, cr, cr);
                            }
                            self.asm.cmovcc(Cond::Ne, is64, d, SCRATCH_GP2);
                            self.gp_commit(r, d);
                            if preserve_cond_flags {
                                self.live_flags = Some(LiveFlags::IntRI {
                                    is64: false,
                                    a: cond,
                                    imm: 0,
                                });
                            }
                            return Ok(());
                        }
                    }
                    if !cond_flags_live {
                        self.asm.test_rr(false, cr, cr);
                    }
                    if self.loc(a) == Loc::Gp(d) {
                        let br = self.gp_read_preserve_flags(b, SCRATCH_GP2);
                        self.asm.cmovcc(Cond::E, is64, d, br);
                    } else if self.loc(b) == Loc::Gp(d) {
                        let ar = self.gp_read_preserve_flags(a, SCRATCH_GP2);
                        self.asm.cmovcc(Cond::Ne, is64, d, ar);
                    } else {
                        let ar = self.gp_read_preserve_flags(a, SCRATCH_GP2);
                        let br = self.gp_read_preserve_flags(b, d);
                        if br != d {
                            self.asm.mov_rr(is64, d, br);
                        }
                        self.asm.cmovcc(Cond::Ne, is64, d, ar);
                    }
                    self.gp_commit(r, d);
                    if preserve_cond_flags {
                        self.live_flags = Some(LiveFlags::IntRI {
                            is64: false,
                            a: cond,
                            imm: 0,
                        });
                    }
                }
            }
            Op::CmpSelect { kind, a, b, tv, fv } => {
                let r = res.unwrap();
                let ty = self.ty(r);
                // Emit comparison flags for `kind` (reusing live integer RFLAGS when identical/swapped).
                let emit_cmp_flags = |l: &mut Lower| -> (Cond, Option<CmpOp>, Option<LiveFlags>) {
                    match kind {
                        CmpBranchKind::I32(cop) => {
                            if prev_flags == Some(LiveFlags::IntRR { is64: false, a, b }) {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            if prev_flags
                                == Some(LiveFlags::IntRR {
                                    is64: false,
                                    a: b,
                                    b: a,
                                })
                            {
                                return (cmp_to_cond(cop.swap()), None, prev_flags);
                            }
                            l.emit_cmp_vals(false, a, b);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRR { is64: false, a, b }),
                            )
                        }
                        CmpBranchKind::I32Imm(cop, imm) => {
                            if prev_flags
                                == Some(LiveFlags::IntRI {
                                    is64: false,
                                    a,
                                    imm,
                                })
                            {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            l.emit_cmp_imm(false, a, imm);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRI {
                                    is64: false,
                                    a,
                                    imm,
                                }),
                            )
                        }
                        CmpBranchKind::I64(cop) => {
                            if prev_flags == Some(LiveFlags::IntRR { is64: true, a, b }) {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            if prev_flags
                                == Some(LiveFlags::IntRR {
                                    is64: true,
                                    a: b,
                                    b: a,
                                })
                            {
                                return (cmp_to_cond(cop.swap()), None, prev_flags);
                            }
                            l.emit_cmp_vals(true, a, b);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRR { is64: true, a, b }),
                            )
                        }
                        CmpBranchKind::I64Imm(cop, imm) => {
                            if prev_flags == Some(LiveFlags::IntRI { is64: true, a, imm }) {
                                return (cmp_to_cond(cop), None, prev_flags);
                            }
                            l.emit_cmp_imm(true, a, imm);
                            (
                                cmp_to_cond(cop),
                                None,
                                Some(LiveFlags::IntRI { is64: true, a, imm }),
                            )
                        }
                        CmpBranchKind::F32(cop) | CmpBranchKind::F64(cop) => {
                            let is64 = matches!(kind, CmpBranchKind::F64(_));
                            let (c, eq_ne) = match cop {
                                CmpOp::GtS => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, ar, b);
                                    (Cond::A, None)
                                }
                                CmpOp::GeS => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, ar, b);
                                    (Cond::Ae, None)
                                }
                                CmpOp::LtS => {
                                    let br = l.fp_read(b, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, br, a);
                                    (Cond::A, None)
                                }
                                CmpOp::LeS => {
                                    let br = l.fp_read(b, SCRATCH_FP1);
                                    l.emit_ucomi_rhs(is64, br, a);
                                    (Cond::Ae, None)
                                }
                                CmpOp::Eq => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    if a == b {
                                        if is64 {
                                            l.asm.ucomisd(ar, ar);
                                        } else {
                                            l.asm.ucomiss(ar, ar);
                                        }
                                        (Cond::Np, None)
                                    } else {
                                        l.emit_ucomi_rhs(is64, ar, b);
                                        (Cond::E, Some(CmpOp::Eq))
                                    }
                                }
                                CmpOp::Ne => {
                                    let ar = l.fp_read(a, SCRATCH_FP1);
                                    if a == b {
                                        if is64 {
                                            l.asm.ucomisd(ar, ar);
                                        } else {
                                            l.asm.ucomiss(ar, ar);
                                        }
                                        (Cond::P, None)
                                    } else {
                                        l.emit_ucomi_rhs(is64, ar, b);
                                        (Cond::Ne, Some(CmpOp::Ne))
                                    }
                                }
                                _ => unreachable!(),
                            };
                            (c, eq_ne, None)
                        }
                    }
                };
                if !ty.is_fp() {
                    let is64 = ty == Ty::I64;
                    let d = self.gp_write_reg(r);
                    let (cond, fp_eq_ne, next_flags) = emit_cmp_flags(self);
                    // Note: `gp_read_preserve_flags` & `mov` NEVER modify EFLAGS on x86-64 (even for 0)!
                    if let Some(fp_op) = fp_eq_ne {
                        // Unordered-safe branchless FP Eq/Ne select:
                        //   Eq: true iff ZF=1 && PF=0 -> start with fv, cmove tv, cmovp fv
                        //   Ne: true iff ZF=0 || PF=1 -> start with fv, cmovne tv, cmovp tv
                        let tv_reg = if self.loc(tv) == Loc::Gp(d) {
                            self.asm.mov_rr(is64, SCRATCH_GP2, d);
                            SCRATCH_GP2
                        } else {
                            self.gp_read_preserve_flags(tv, SCRATCH_GP2)
                        };
                        let fv_reg = if self.loc(fv) == Loc::Gp(d) {
                            d
                        } else {
                            let fr = self.gp_read_preserve_flags(fv, d);
                            if fr != d {
                                self.asm.mov_rr(is64, d, fr);
                            }
                            fr
                        };
                        if fp_op == CmpOp::Eq {
                            // Need a register holding `fv` for `cmovp` that isn't `d`!
                            let fv_hold = if fv_reg != d {
                                fv_reg
                            } else {
                                // `d` originally held `fv`; save `fv` into `SCRATCH_GP1` if `d != SCRATCH_GP1`!
                                if d != SCRATCH_GP1 {
                                    self.asm.mov_rr(is64, SCRATCH_GP1, d);
                                    SCRATCH_GP1
                                } else {
                                    // `dst` is spilled (`d == SCRATCH_GP1`), reload `fv` via stack isn't clobbered by cmov.
                                    let lbl_f = self.asm.new_label();
                                    self.asm.jcc(Cond::P, lbl_f);
                                    self.asm.cmovcc(Cond::E, is64, d, tv_reg);
                                    self.asm.bind(lbl_f);
                                    self.gp_commit(r, d);
                                    return Ok(());
                                }
                            };
                            self.asm.cmovcc(Cond::E, is64, d, tv_reg);
                            self.asm.cmovcc(Cond::P, is64, d, fv_hold);
                        } else {
                            self.asm.cmovcc(Cond::Ne, is64, d, tv_reg);
                            self.asm.cmovcc(Cond::P, is64, d, tv_reg);
                        }
                    } else if matches!(
                        (self.loc(tv), self.loc(fv)),
                        (
                            Loc::Remat(RematConst::I32(1) | RematConst::I64(1)),
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                        )
                    ) {
                        self.asm.setcc(cond, d);
                        self.asm.movzx_rr8(d, d);
                    } else if matches!(
                        (self.loc(tv), self.loc(fv)),
                        (
                            Loc::Remat(RematConst::I32(0) | RematConst::I64(0)),
                            Loc::Remat(RematConst::I32(1) | RematConst::I64(1))
                        )
                    ) {
                        self.asm.setcc(cond.invert(), d);
                        self.asm.movzx_rr8(d, d);
                    } else if self.loc(tv) == Loc::Gp(d) {
                        let fv_reg = self.gp_read_preserve_flags(fv, SCRATCH_GP2);
                        self.asm.cmovcc(cond.invert(), is64, d, fv_reg);
                    } else if self.loc(fv) == Loc::Gp(d) {
                        let tv_reg = self.gp_read_preserve_flags(tv, SCRATCH_GP2);
                        self.asm.cmovcc(cond, is64, d, tv_reg);
                    } else {
                        let tv_reg = self.gp_read_preserve_flags(tv, SCRATCH_GP2);
                        let fr = self.gp_read_preserve_flags(fv, d);
                        if fr != d {
                            self.asm.mov_rr(is64, d, fr);
                        }
                        self.asm.cmovcc(cond, is64, d, tv_reg);
                    }
                    self.gp_commit(r, d);
                    self.live_flags = next_flags;
                } else {
                    // Bit-exact branchless SSE2 `minss`/`maxss`/`minsd`/`maxsd` fast path:
                    // On x86-64, `MIN(dst, src)` computes `if dst < src { dst } else { src }` and
                    // `MAX(dst, src)` computes `if dst > src { dst } else { src }`, returning `src`
                    // unchanged whenever either operand is NaN or they compare equal (`±0.0`). Thus:
                    //   select(tv, fv, tv < fv) / select(tv, fv, fv > tv) === MIN(tv, fv)
                    //   select(tv, fv, tv > fv) / select(tv, fv, fv < tv) === MAX(tv, fv)
                    // bit-for-bit across all 2^32 / 2^64 bit patterns (including NaN payloads and ±0.0).
                    // For non-strict `<=` / `>=`, equality can only differ in bit pattern for `+0.0 == -0.0`,
                    // so `select(tv, fv, tv <= fv)` === `MIN(tv, fv)` and `select(tv, fv, tv >= fv)` === `MAX(tv, fv)`
                    // are also 100% bit-exact whenever either `tv` or `fv` is a non-zero, non-NaN constant.
                    let sse_minmax: Option<(bool, bool)> = match (ty, kind) {
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LtS)) if a == tv && b == fv => {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GtS)) if a == fv && b == tv => {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GtS)) if a == tv && b == fv => {
                            Some((false, true))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LtS)) if a == fv && b == tv => {
                            Some((false, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LtS)) if a == tv && b == fv => {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GtS)) if a == fv && b == tv => {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GtS)) if a == tv && b == fv => {
                            Some((true, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LtS)) if a == fv && b == tv => {
                            Some((true, true))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, false))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::GeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, true))
                        }
                        (Ty::F32, CmpBranchKind::F32(CmpOp::LeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((false, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, false))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::GeS))
                            if a == tv
                                && b == fv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, true))
                        }
                        (Ty::F64, CmpBranchKind::F64(CmpOp::LeS))
                            if a == fv
                                && b == tv
                                && (self.is_nonzero_non_nan_fp_const(tv)
                                    || self.is_nonzero_non_nan_fp_const(fv)) =>
                        {
                            Some((true, true))
                        }
                        _ => None,
                    };
                    if let Some((is64, is_max)) = sse_minmax {
                        let d = self.fp_write_reg(r);
                        let emit_rr = |asm: &mut Asm, dst: Xmm, src: Xmm| match (is64, is_max) {
                            (false, false) => asm.minss(dst, src),
                            (false, true) => asm.maxss(dst, src),
                            (true, false) => asm.minsd(dst, src),
                            (true, true) => asm.maxsd(dst, src),
                        };
                        if self.loc(fv) == Loc::Xmm(d) && self.loc(tv) != Loc::Xmm(d) {
                            // Preserve `fv` in SCRATCH_FP2 before overwriting `d` with `tv`.
                            self.asm.movaps_rr(SCRATCH_FP2, d);
                            let tr = self.fp_read(tv, d);
                            if tr != d {
                                self.asm.movaps_rr(d, tr);
                            }
                            emit_rr(&mut self.asm, d, SCRATCH_FP2);
                        } else {
                            let tr = self.fp_read(tv, d);
                            if tr != d {
                                self.asm.movaps_rr(d, tr);
                            }
                            match self.loc(fv) {
                                Loc::Spill(off) => {
                                    let m = Mem::base_disp(Gp::Rsp, off);
                                    match (is64, is_max) {
                                        (false, false) => self.asm.minss_xm(d, m),
                                        (false, true) => self.asm.maxss_xm(d, m),
                                        (true, false) => self.asm.minsd_xm(d, m),
                                        (true, true) => self.asm.maxsd_xm(d, m),
                                    }
                                }
                                Loc::Remat(RematConst::F32(bits)) if !is64 && bits != 0 => {
                                    let loff = self.asm.intern_f32(bits);
                                    self.asm.xmm_rip_op(
                                        Some(0xf3),
                                        if is_max { 0x5f } else { 0x5d },
                                        d,
                                        RelocTarget::LocalRodata(loff),
                                    );
                                }
                                Loc::Remat(RematConst::F64(bits)) if is64 && bits != 0 => {
                                    let loff = self.asm.intern_f64(bits);
                                    self.asm.xmm_rip_op(
                                        Some(0xf2),
                                        if is_max { 0x5f } else { 0x5d },
                                        d,
                                        RelocTarget::LocalRodata(loff),
                                    );
                                }
                                _ => {
                                    let fr = self.fp_read(fv, SCRATCH_FP2);
                                    emit_rr(&mut self.asm, d, fr);
                                }
                            }
                        }
                        self.fp_commit(r, d);
                        return Ok(());
                    }
                    let d = self.fp_write_reg(r);
                    let (cond, fp_eq_ne, _) = emit_cmp_flags(self);
                    let lbl_use_tv = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    let tv_same = self.loc(tv) == Loc::Xmm(d);
                    let fv_same = self.loc(fv) == Loc::Xmm(d);
                    if fp_eq_ne.is_none() && fv_same {
                        // `d` already holds `fv`! Only overwrite with `tv` if condition is true.
                        self.asm.jcc(cond.invert(), lbl_done);
                        let tr = self.fp_read(tv, d);
                        if tr != d {
                            self.asm.movaps_rr(d, tr);
                        }
                        self.asm.bind(lbl_done);
                    } else if fp_eq_ne.is_none() {
                        // SSE `movaps`/`movss`/`movsd`/`xorps` NEVER modify EFLAGS on x86-64:
                        // preload `tv` into `d` (unless `tv_same`), skip `fv` with a single `jcc` (zero `jmp`!).
                        if !tv_same {
                            let tr = self.fp_read(tv, d);
                            if tr != d {
                                self.asm.movaps_rr(d, tr);
                            }
                        }
                        self.asm.jcc(cond, lbl_done);
                        let fr = self.fp_read(fv, d);
                        if fr != d {
                            self.asm.movaps_rr(d, fr);
                        }
                        self.asm.bind(lbl_done);
                    } else {
                        match fp_eq_ne {
                            Some(CmpOp::Eq) => {
                                let lbl_fv = self.asm.new_label();
                                self.asm.jcc(Cond::P, lbl_fv);
                                self.asm.jcc(Cond::E, lbl_use_tv);
                                self.asm.bind(lbl_fv);
                            }
                            Some(CmpOp::Ne) => {
                                self.asm.jcc(Cond::P, lbl_use_tv);
                                self.asm.jcc(Cond::Ne, lbl_use_tv);
                            }
                            _ => {
                                self.asm.jcc(cond, lbl_use_tv);
                            }
                        }
                        let fr = self.fp_read(fv, d);
                        if fr != d {
                            self.asm.movaps_rr(d, fr);
                        }
                        self.asm.jmp(lbl_done);
                        self.asm.bind(lbl_use_tv);
                        let tr = self.fp_read(tv, d);
                        if tr != d {
                            self.asm.movaps_rr(d, tr);
                        }
                        self.asm.bind(lbl_done);
                    }
                    self.fp_commit(r, d);
                }
            }
            // Keep this match exhaustive as opcode families are lowered in their own modules.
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
            | Op::MemFillConst { .. }
            | Op::AtomicFence
            | Op::AtomicLoad { .. }
            | Op::AtomicStore { .. }
            | Op::AtomicRmw { .. }
            | Op::AtomicCmpxchg { .. }
            | Op::AtomicWait { .. }
            | Op::AtomicNotify { .. } => {
                self.emit_memory_inst(res, op, bounds_check_guard_covered)?
            }
            Op::MemByteSum { .. }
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
            | Op::V128Un { .. }
            | Op::V128Bin { .. }
            | Op::V128Ternary { .. }
            | Op::V128ToI32 { .. }
            | Op::V128Shift { .. } => self.emit_simd_inst(res, op)?,
            Op::Call { .. }
            | Op::CallIndirect { .. }
            | Op::ExnAlloc { .. }
            | Op::ExnSetActive(..)
            | Op::ExnGetActive
            | Op::ExnClearActive
            | Op::ExnGetTag(..)
            | Op::TagId(..)
            | Op::FuncRef(..)
            | Op::ExnGetPayload { .. }
            | Op::PgoFuncEnter(..)
            | Op::PgoRecordCi { .. }
            | Op::CiCheckTarget { .. } => self.emit_call_inst(res, op)?,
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
            Op::Trap(code) => {
                let lbl = self.trap_label(code);
                self.asm.jmp(lbl);
            }
        }
        Ok(())
    }

    /// Returns `true` iff `emit_int_cmp_flags_reusing` will consume `prev_flags` instead of
    /// emitting a fresh `cmp`/`test` instruction.
    pub(super) fn will_reuse_int_flags(
        &self,
        prev_flags: Option<LiveFlags>,
        kind: CmpBranchKind,
        a: Val,
        b: Val,
    ) -> bool {
        let Some(pf) = prev_flags else {
            return false;
        };
        match kind {
            CmpBranchKind::I32(cop) | CmpBranchKind::I64(cop) => {
                let is64 = matches!(kind, CmpBranchKind::I64(_));
                if pf == (LiveFlags::IntRR { is64, a, b })
                    || pf == (LiveFlags::IntRR { is64, a: b, b: a })
                {
                    return true;
                }
                if matches!(cop, CmpOp::Eq | CmpOp::Ne) {
                    let is_zero = |loc: Loc| {
                        matches!(
                            (is64, loc),
                            (false, Loc::Remat(RematConst::I32(0)))
                                | (true, Loc::Remat(RematConst::I64(0)))
                        )
                    };
                    if is_zero(self.loc(b)) && pf == (LiveFlags::IntZero { is64, val: a }) {
                        return true;
                    }
                    if is_zero(self.loc(a)) && pf == (LiveFlags::IntZero { is64, val: b }) {
                        return true;
                    }
                }
                false
            }
            CmpBranchKind::I32Imm(cop, imm) | CmpBranchKind::I64Imm(cop, imm) => {
                let is64 = matches!(kind, CmpBranchKind::I64Imm(..));
                pf == (LiveFlags::IntRI { is64, a, imm })
                    || (imm == 0
                        && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                        && pf == (LiveFlags::IntZero { is64, val: a }))
            }
            _ => false,
        }
    }

    fn cmp_immediate(&self, is64: bool, v: Val) -> Option<i32> {
        match (is64, self.loc(v)) {
            (false, Loc::Remat(RematConst::I32(c))) => Some(c),
            (true, Loc::Remat(RematConst::I64(c))) => i32::try_from(c).ok(),
            _ => None,
        }
    }

    fn emit_cmp_vals(&mut self, is64: bool, a: Val, b: Val) {
        if let Some(imm) = self.cmp_immediate(is64, b) {
            self.emit_cmp_imm(is64, a, imm);
            return;
        }
        let ar = self.gp_read(a, SCRATCH_GP1);
        let br = if let Loc::Spill(off) = self.loc(b) {
            let Some(reg) = self.spill_cache.lookup(b, self.asm.code.len()) else {
                self.asm.cmp_rm(is64, ar, Mem::base_disp(Gp::Rsp, off));
                return;
            };
            reg
        } else {
            self.gp_read(b, SCRATCH_GP2)
        };
        self.asm.cmp_rr(is64, ar, br);
    }

    fn emit_cmp_imm(&mut self, is64: bool, val: Val, imm: i32) {
        let reg = if let Loc::Spill(off) = self.loc(val) {
            let Some(reg) = self.spill_cache.lookup(val, self.asm.code.len()) else {
                self.asm.cmp_mi(is64, Mem::base_disp(Gp::Rsp, off), imm);
                return;
            };
            reg
        } else {
            self.gp_read(val, SCRATCH_GP1)
        };
        if imm == 0 {
            self.asm.test_rr(is64, reg, reg);
        } else {
            self.asm.cmp_ri(is64, reg, imm);
        }
    }

    /// Emits integer comparison flags for `kind` (`I32`/`I32Imm`/`I64`/`I64Imm`), reusing
    /// `prev_flags` when the exact (or swapped) operands are already live in `RFLAGS`.
    pub(super) fn emit_int_cmp_flags_reusing(
        &mut self,
        prev_flags: Option<LiveFlags>,
        kind: CmpBranchKind,
        a: Val,
        b: Val,
    ) -> Cond {
        match kind {
            CmpBranchKind::I32(cop) | CmpBranchKind::I64(cop) => {
                let is64 = matches!(kind, CmpBranchKind::I64(_));
                if prev_flags == Some(LiveFlags::IntRR { is64, a, b }) {
                    return cmp_to_cond(cop);
                }
                if prev_flags == Some(LiveFlags::IntRR { is64, a: b, b: a }) {
                    return cmp_to_cond(cop.swap());
                }
                if let Some(imm) = self.cmp_immediate(is64, b) {
                    if imm == 0
                        && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                        && prev_flags == Some(LiveFlags::IntZero { is64, val: a })
                    {
                        return cmp_to_cond(cop);
                    }
                    self.emit_cmp_imm(is64, a, imm);
                    return cmp_to_cond(cop);
                }
                if let Some(imm) = self.cmp_immediate(is64, a) {
                    if imm == 0
                        && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                        && prev_flags == Some(LiveFlags::IntZero { is64, val: b })
                    {
                        return cmp_to_cond(cop.swap());
                    }
                    self.emit_cmp_imm(is64, b, imm);
                    return cmp_to_cond(cop.swap());
                }
                self.emit_cmp_vals(is64, a, b);
                cmp_to_cond(cop)
            }
            CmpBranchKind::I32Imm(cop, imm) | CmpBranchKind::I64Imm(cop, imm) => {
                let is64 = matches!(kind, CmpBranchKind::I64Imm(..));
                if prev_flags == Some(LiveFlags::IntRI { is64, a, imm }) {
                    return cmp_to_cond(cop);
                }
                if imm == 0
                    && matches!(cop, CmpOp::Eq | CmpOp::Ne)
                    && prev_flags == Some(LiveFlags::IntZero { is64, val: a })
                {
                    return cmp_to_cond(cop);
                }
                self.emit_cmp_imm(is64, a, imm);
                cmp_to_cond(cop)
            }
            _ => unreachable!("expected integer CmpBranchKind"),
        }
    }

    /// The wrapped sum is smaller than either addend exactly when ADD sets CF.
    pub(super) fn try_fuse_add_carry(
        &mut self,
        first: crate::x64::ir::Inst,
        second: crate::x64::ir::Inst,
    ) -> bool {
        let (Op::I64Bin(IntBinOp::Add, a, b), Op::I64Cmp(op, lhs, rhs)) = (first.op, second.op)
        else {
            return false;
        };
        let sum = first.res.unwrap();
        let (wrapped, addend) = match op {
            CmpOp::LtU => (lhs, rhs),
            CmpOp::GtU => (rhs, lhs),
            _ => return false,
        };
        if wrapped != sum || (addend != a && addend != b) {
            return false;
        }
        let (Loc::Gp(left), Loc::Gp(right), Loc::Gp(dst)) =
            (self.loc(a), self.loc(b), self.loc(sum))
        else {
            return false;
        };
        if dst == right {
            self.asm.add_rr(true, dst, left);
        } else {
            self.asm.mov_rr(true, dst, left);
            self.asm.add_rr(true, dst, right);
        }
        let carry = second.res.unwrap();
        let reg = self.gp_write_reg(carry);
        self.asm.setcc(Cond::B, reg);
        self.asm.movzx_rr8(reg, reg);
        self.spill_cache.clear();
        self.gp_commit(carry, reg);
        self.live_flags = None;
        true
    }

    /// Fuses adjacent `(I64Bin(Mul, a, b), I64Bin(MulHiU|MulHiS, a, b))` (in either order,
    /// matching commutative operand pairs) into a single x86-64 `mul r10` / `imul r10` writing
    /// both `lo` (`RAX`) and `hi` (`RDX`).
    pub(super) fn try_fuse_mul_wide(
        &mut self,
        i0: crate::x64::ir::Inst,
        i1: crate::x64::ir::Inst,
    ) -> bool {
        let (Some(r0), Some(r1)) = (i0.res, i1.res) else {
            return false;
        };
        let (lo, hi, signed, a, b) = match (i0.op, i1.op) {
            (
                Op::I64Bin(IntBinOp::Mul, a0, b0),
                Op::I64Bin(op @ (IntBinOp::MulHiU | IntBinOp::MulHiS), a1, b1),
            ) if (a0 == a1 && b0 == b1) || (a0 == b1 && b0 == a1) => {
                (r0, r1, op == IntBinOp::MulHiS, a0, b0)
            }
            (
                Op::I64Bin(op @ (IntBinOp::MulHiU | IntBinOp::MulHiS), a0, b0),
                Op::I64Bin(IntBinOp::Mul, a1, b1),
            ) if (a0 == a1 && b0 == b1) || (a0 == b1 && b0 == a1) => {
                (r1, r0, op == IntBinOp::MulHiS, a0, b0)
            }
            _ => return false,
        };
        if lo == hi || lo == a || lo == b || hi == a || hi == b {
            return false;
        }
        let lo_loc = self.loc(lo);
        let hi_loc = self.loc(hi);
        if lo_loc == hi_loc {
            return false;
        }
        self.live_flags = None;
        let br = self.gp_read(b, SCRATCH_GP2);
        if br != SCRATCH_GP2 {
            self.asm.mov_rr(true, SCRATCH_GP2, br);
        }
        self.spill_cache.scratch = [None, None];
        self.spill_cache.zero_gap = None;
        let ar = self.gp_read(a, Gp::Rax);
        if ar != Gp::Rax {
            self.asm.mov_rr(true, Gp::Rax, ar);
        }
        if signed {
            self.asm.imul1_r(true, SCRATCH_GP2);
        } else {
            self.asm.mul_r(true, SCRATCH_GP2);
        }
        self.spill_cache.clear();
        if lo_loc == Loc::Gp(Gp::Rdx) && hi_loc == Loc::Gp(Gp::Rax) {
            self.asm.mov_rr(true, SCRATCH_GP1, Gp::Rax);
            self.asm.mov_rr(true, Gp::Rax, Gp::Rdx);
            self.asm.mov_rr(true, Gp::Rdx, SCRATCH_GP1);
        } else if lo_loc == Loc::Gp(Gp::Rdx) {
            self.gp_commit(hi, Gp::Rdx);
            self.gp_commit(lo, Gp::Rax);
        } else {
            self.gp_commit(lo, Gp::Rax);
            self.gp_commit(hi, Gp::Rdx);
        }
        true
    }
}
