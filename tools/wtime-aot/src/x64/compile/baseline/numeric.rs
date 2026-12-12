//! Scalar arithmetic. Operand bits stay in integer registers between operations.
use super::emit::Emitter;
use crate::x64::HELPER_TRUNC_BASE;
use crate::x64::asm::{
    Cond,
    Gp::*,
    RelocTarget,
    Xmm::{Xmm0, Xmm1, Xmm15},
};

impl Emitter<'_> {
    pub(super) fn numeric(&mut self, op: u16, flags_used: bool) -> Option<()> {
        match op {
            0x45 | 0x50 => {
                let wide = op == 0x50;
                if let Some(mem) = self.take_mem() {
                    self.a.cmp_mi8(wide, mem, 0);
                } else {
                    let lhs = self.compare_lhs(wide);
                    self.a.test_rr(wide, lhs, lhs);
                }
                self.compare(Cond::E);
            }
            0x46..=0x4f | 0x51..=0x5a => {
                let wide = op >= 0x51;
                if let Some(imm) = self.take_imm(wide) {
                    if let Some(mem) = self.take_mem() {
                        self.a.cmp_mi(wide, mem, imm);
                    } else {
                        let lhs = self.compare_lhs(wide);
                        self.a.cmp_ri(wide, lhs, imm);
                    }
                } else if let Some(mem) = self.take_mem() {
                    let lhs = self.compare_lhs(wide);
                    self.a.cmp_rm(wide, lhs, mem);
                } else {
                    let rhs = self.pop_rhs(wide);
                    let lhs = self.compare_lhs(wide);
                    self.a.cmp_rr(wide, lhs, rhs);
                }
                let idx = op - if wide { 0x51 } else { 0x46 };
                self.compare(
                    [
                        Cond::E,
                        Cond::Ne,
                        Cond::L,
                        Cond::B,
                        Cond::G,
                        Cond::A,
                        Cond::Le,
                        Cond::Be,
                        Cond::Ge,
                        Cond::Ae,
                    ][idx as usize],
                );
            }
            0x5b..=0x66 => {
                let double = op >= 0x61;
                let kind = op - if double { 0x61 } else { 0x5b };
                self.pop_float(Xmm1, double);
                self.pop_float(Xmm0, double);
                let (lhs, rhs) = if matches!(kind, 2 | 4) {
                    (Xmm1, Xmm0)
                } else {
                    (Xmm0, Xmm1)
                };
                if double {
                    self.a.ucomisd(lhs, rhs);
                } else {
                    self.a.ucomiss(lhs, rhs);
                }
                // Unordered sets ZF, CF and PF. Use ordered above/above-equal
                // for relational tests and explicitly combine parity for eq/ne.
                if kind <= 1 {
                    self.a.setcc(Cond::E, Rax);
                    self.a.setcc(Cond::Np, Rcx);
                    self.a.movzx_rr8(Rax, Rax);
                    self.a.and_rr(false, Rax, Rcx);
                    if flags_used {
                        self.compare(if kind == 0 { Cond::Ne } else { Cond::E });
                    } else if kind == 1 {
                        self.a.xor_ri(false, Rax, 1);
                    }
                } else {
                    self.compare(if kind < 4 { Cond::A } else { Cond::Ae });
                }
            }
            0x67..=0x8a => {
                let wide = op >= 0x79;
                let kind = op - if wide { 0x79 } else { 0x67 };
                let commutative = matches!(kind, 3 | 5 | 10..=12);
                if commutative {
                    self.commute_rhs();
                }
                if matches!(kind,3..=5|10..=17)
                    && let Some(imm) = self.take_imm(wide)
                {
                    self.pop_alu(wide);
                    match kind {
                        3 => self.a.add_ri(wide, Rax, imm),
                        4 => self.a.sub_ri(wide, Rax, imm),
                        5 => self.a.imul_rri(wide, Rax, Rax, imm),
                        10 => self.a.and_ri(wide, Rax, imm),
                        11 => self.a.or_ri(wide, Rax, imm),
                        12 => self.a.xor_ri(wide, Rax, imm),
                        13 => self.a.shl_imm(wide, Rax, imm as u8),
                        14 => self.a.sar_imm(wide, Rax, imm as u8),
                        15 => self.a.shr_imm(wide, Rax, imm as u8),
                        16 => self.a.rol_imm(wide, Rax, imm as u8),
                        17 => self.a.ror_imm(wide, Rax, imm as u8),
                        _ => unreachable!(),
                    }
                    self.result();
                    return Some(());
                }
                if (commutative || kind == 4)
                    && let Some(mem) = self.pop_alu_mem(wide, commutative)
                {
                    match kind {
                        3 => self.a.add_rm(wide, Rax, mem),
                        4 => self.a.sub_rm(wide, Rax, mem),
                        5 => self.a.imul_rm(wide, Rax, mem),
                        10 => self.a.and_rm(wide, Rax, mem),
                        11 => self.a.or_rm(wide, Rax, mem),
                        12 => self.a.xor_rm(wide, Rax, mem),
                        _ => unreachable!(),
                    }
                    self.result();
                    return Some(());
                }
                let rhs = if matches!(kind, 3..=5 | 10..=12) {
                    self.pop_rhs(wide)
                } else {
                    if kind >= 3 {
                        self.pop(Rcx, wide);
                    }
                    Rcx
                };
                self.pop_alu(wide);
                match kind {
                    0 | 1 => {
                        let bits = if wide { 64 } else { 32 };
                        if kind == 0 {
                            self.a.bsr(wide, Rax, Rax);
                            self.a.mov_ri32_preserve_flags(Rcx, 2 * bits - 1);
                            self.a.cmovcc(Cond::E, wide, Rax, Rcx);
                            self.a.xor_ri(false, Rax, bits as i32 - 1);
                        } else {
                            self.a.mov_ri32(Rcx, bits);
                            self.a.bsf(wide, Rax, Rax);
                            self.a.cmovcc(Cond::E, wide, Rax, Rcx);
                        }
                    }
                    2 => self.a.popcnt(wide, Rax, Rax),
                    3 => self.a.add_rr(wide, Rax, rhs),
                    4 => self.a.sub_rr(wide, Rax, rhs),
                    5 => self.a.imul_rr(wide, Rax, rhs),
                    6..=9 => self.div(wide, kind == 6 || kind == 8, kind >= 8),
                    10 => self.a.and_rr(wide, Rax, rhs),
                    11 => self.a.or_rr(wide, Rax, rhs),
                    12 => self.a.xor_rr(wide, Rax, rhs),
                    13 => self.a.shl_cl(wide, Rax),
                    14 => self.a.sar_cl(wide, Rax),
                    15 => self.a.shr_cl(wide, Rax),
                    16 => self.a.rol_cl(wide, Rax),
                    17 => self.a.ror_cl(wide, Rax),
                    _ => unreachable!(),
                }
            }
            0x8b..=0xa6 => {
                let double = op >= 0x99;
                let kind = op - if double { 0x99 } else { 0x8b };
                if matches!(kind, 11..=13) {
                    return None;
                }
                if kind < 2 {
                    self.pop(Rax, double);
                    let sign = if double { 1 << 63 } else { 1 << 31 };
                    if kind == 0 {
                        self.a.mov_ri64(Rcx, !sign);
                        self.a.and_rr(double, Rax, Rcx);
                    } else {
                        self.a.mov_ri64(Rcx, sign);
                        self.a.xor_rr(double, Rax, Rcx);
                    }
                    self.result();
                    return Some(());
                }
                if kind >= 7 {
                    self.pop_float(Xmm1, double);
                }
                self.pop_float(Xmm0, double);
                if double {
                    match kind {
                        2..=5 => self
                            .a
                            .roundsd(Xmm0, Xmm0, [10, 9, 11, 8][kind as usize - 2]),
                        6 => self.a.sqrtsd(Xmm0, Xmm0),
                        7 => self.a.addsd(Xmm0, Xmm1),
                        8 => self.a.subsd(Xmm0, Xmm1),
                        9 => self.a.mulsd(Xmm0, Xmm1),
                        10 => self.a.divsd(Xmm0, Xmm1),
                        _ => unreachable!(),
                    }
                    self.a.movq_rx(Rax, Xmm0);
                } else {
                    match kind {
                        2..=5 => self
                            .a
                            .roundss(Xmm0, Xmm0, [10, 9, 11, 8][kind as usize - 2]),
                        6 => self.a.sqrtss(Xmm0, Xmm0),
                        7 => self.a.addss(Xmm0, Xmm1),
                        8 => self.a.subss(Xmm0, Xmm1),
                        9 => self.a.mulss(Xmm0, Xmm1),
                        10 => self.a.divss(Xmm0, Xmm1),
                        _ => unreachable!(),
                    }
                    self.a.movd_rx(Rax, Xmm0);
                }
            }
            0xa7 | 0xad => self.pop(Rax, false),
            0xa8..=0xab | 0xae..=0xb1 | 0xfc00..=0xfc07 => {
                // Same order as TruncOp and the shared runtime helper table.
                let id = match op {
                    0xa8..=0xab => op - 0xa8,
                    0xae..=0xb1 => op - 0xae + 4,
                    _ => op - 0xfc00 + 8,
                };
                self.pop(Rax, true);
                self.a.movq_xr(Xmm15, Rax);
                self.a
                    .call_reloc(RelocTarget::Helper(HELPER_TRUNC_BASE + u32::from(id)));
                if id < 8 {
                    self.propagate();
                }
            }
            0xac | 0xc4 => {
                self.pop(Rax, false);
                self.a.movsxd_rr(Rax, Rax);
            }
            0xb2..=0xb4 | 0xb7..=0xb9 => {
                self.pop(Rax, matches!(op, 0xb4 | 0xb9));
                if op < 0xb7 {
                    self.a.cvtsi2ss(op != 0xb2, Xmm0, Rax);
                    self.a.movd_rx(Rax, Xmm0);
                } else {
                    self.a.cvtsi2sd(op != 0xb7, Xmm0, Rax);
                    self.a.movq_rx(Rax, Xmm0);
                }
            }
            0xb6 | 0xbb => {
                self.pop(Rax, true);
                self.a.movq_xr(Xmm0, Rax);
                if op == 0xb6 {
                    self.a.cvtsd2ss(Xmm0, Xmm0);
                    self.a.movd_rx(Rax, Xmm0);
                } else {
                    self.a.cvtss2sd(Xmm0, Xmm0);
                    self.a.movq_rx(Rax, Xmm0);
                }
            }
            0xbc..=0xbf => return Some(()),
            0xc0..=0xc3 => {
                self.pop(Rax, false);
                if op.is_multiple_of(2) {
                    self.a.movsx_rr8(op >= 0xc2, Rax, Rax);
                } else {
                    self.a.movsx_rr16(op >= 0xc2, Rax, Rax);
                }
            }
            _ => return None,
        }
        self.result();
        Some(())
    }

    fn compare(&mut self, c: Cond) {
        self.comparison = Some(c);
    }

    fn div(&mut self, wide: bool, signed: bool, rem: bool) {
        let zero = *self.div_zero.get_or_insert_with(|| self.a.new_label());
        self.a.test_rr(wide, Rcx, Rcx);
        self.a.jcc(Cond::E, zero);
        if signed {
            let done = self.a.new_label();
            self.a.cmp_ri(wide, Rcx, -1);
            if rem {
                // MIN % -1 is zero, even though idiv would fault.
                self.a.mov_ri32_preserve_flags(Rdx, 0);
                self.a.jcc(Cond::E, done);
            } else {
                let overflow = *self.overflow.get_or_insert_with(|| self.a.new_label());
                self.a.jcc(Cond::Ne, done);
                self.a.mov_ri64(Rdx, if wide { 1 << 63 } else { 1 << 31 });
                self.a.cmp_rr(wide, Rax, Rdx);
                self.a.jcc(Cond::E, overflow);
                self.a.bind(done);
            }
            if wide {
                self.a.cqo();
            } else {
                self.a.cdq();
            }
            self.a.idiv_r(wide, Rcx);
            if rem {
                self.a.bind(done);
            }
        } else {
            self.a.xor_rr(false, Rdx, Rdx);
            self.a.div_r(wide, Rcx);
        }
        if rem {
            self.a.mov_rr(wide, Rax, Rdx);
        }
    }
}
