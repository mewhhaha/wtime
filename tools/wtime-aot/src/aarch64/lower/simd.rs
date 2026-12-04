//! SIMD instructions and vectorized loops.

use super::moves::{MoveLoc, emit_parallel_moves};
use super::{CTX_REG, LowerA64, MEM_BASE_REG, SFP1, SFP2, SGP1, SGP2, SGP3, emit_load_off};
use crate::aarch64::asm::{A64Asm, A64RelocTarget, Cond, Reg, VReg};
use crate::aarch64::regalloc::{A64Loc, A64RematConst};
use crate::aarch64::simd_lower::{
    emit_a64_v128_bin, emit_a64_v128_shift, emit_a64_v128_shift_imm, emit_a64_v128_shuffle,
    emit_a64_v128_to_i32, emit_a64_v128_un,
};
use crate::x64::ir::{
    ByteMaskCombine, FloatBinOp, Op, SimdLaneKind, SimdSplatKind, Ty, Val, ValRange, VecElemKind,
    VecReduceKind,
};
use crate::x64::{OFF_SCRATCH_TMP, OFF_SCRATCH_V128};

impl<'a> LowerA64<'a> {
    fn const_i32_val(&mut self, v: Val) -> Option<i32> {
        let table = self.val_const_i32.get_or_insert_with(|| {
            let mut tbl = vec![None; self.ir.val_tys.len()];
            for bb in &self.ir.blocks {
                for inst in &bb.insts {
                    if let (Some(res), Op::ConstI32(c)) = (inst.res, inst.op) {
                        tbl[res.0 as usize] = Some(c);
                    }
                }
            }
            tbl
        });
        table.get(v.0 as usize).copied().flatten()
    }

    /// Emits `Op::SimdOuterLoop` on ARMv8-A 4-wide NEON using caller-saved `X0..X4` and
    /// `V0..V7, V16..V23` (zero callee-saved registers touched; 100% `A64Vm`-compatible).
    fn emit_simd_outer_loop(&mut self, desc_idx: u32, args: ValRange, res: Val) {
        use crate::x64::ir::{CmpOp, FloatBinOp, FloatUnOp, OuterSimdStep};
        const VREGS: [VReg; 12] = [
            VReg::V0,
            VReg::V1,
            VReg::V2,
            VReg::V3,
            VReg::V4,
            VReg::V5,
            VReg::V6,
            VReg::V7,
            VReg::V16,
            VReg::V17,
            VReg::V18,
            VReg::V19,
        ];
        const V_IT: VReg = VReg::V20;
        const V_ACT: VReg = VReg::V21;
        const VT1: VReg = VReg::V22;
        const VT2: VReg = VReg::V23;

        let desc = self.ir.outer_simd_loops[desc_idx as usize].clone();
        let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();

        let gp_moves = [
            (
                MoveLoc::Gp(Reg::X0),
                MoveLoc::from(self.loc(arg_vals[0])),
                Ty::I32,
            ),
            (
                MoveLoc::Gp(Reg::X1),
                MoveLoc::from(self.loc(arg_vals[1])),
                Ty::I32,
            ),
        ];
        emit_parallel_moves(&mut self.asm, &gp_moves);
        let mut fp_moves: Vec<(MoveLoc, MoveLoc, Ty)> =
            Vec::with_capacity(desc.n_f32_args as usize);
        for k in 0..desc.n_f32_args as usize {
            fp_moves.push((
                MoveLoc::Fp(VREGS[k]),
                MoveLoc::from(self.loc(arg_vals[2 + k])),
                Ty::F32,
            ));
        }
        emit_parallel_moves(&mut self.asm, &fp_moves);

        let lbl_done = self.asm.new_label();
        let lbl_outer = self.asm.new_label();
        let lbl_inner = self.asm.new_label();
        let lbl_inner_done = self.asm.new_label();

        self.asm.mov_imm32(Reg::X2, 0);
        self.asm.cmp_r(false, Reg::X0, Reg::X1);
        self.asm.b_cond(Cond::Hs, lbl_done);
        self.asm.sub_r(false, Reg::X1, Reg::X1, Reg::X0);

        for &r in VREGS.iter().take(desc.n_f32_args as usize) {
            self.asm.dup_elt_128(2, r, r, 0);
        }

        let mut ramp_bytes = [0u8; 16];
        for i in 0u32..4 {
            ramp_bytes[(i as usize) * 4..(i as usize) * 4 + 4].copy_from_slice(&i.to_le_bytes());
        }
        let ramp_off = self.asm.add_local_rodata(16, &ramp_bytes);

        let bcast_u32 = |asm: &mut A64Asm, dst: VReg, bits: u32| {
            if bits == 0 {
                asm.movi_zero_16b(dst);
            } else {
                asm.mov_imm32(SGP1, bits);
                asm.dup_gp_128(2, dst, SGP1);
            }
        };
        let load_ramp = |asm: &mut A64Asm, dst: VReg| {
            asm.adr_reloc(SGP1, A64RelocTarget::LocalRodata(ramp_off));
            asm.ldr_q_uimm(dst, SGP1, 0);
        };
        let emit_step = |asm: &mut A64Asm, st: OuterSimdStep| match st {
            OuterSimdStep::BcastConst { dst, const_idx } => {
                bcast_u32(
                    asm,
                    VREGS[dst as usize],
                    desc.const_f32s[const_idx as usize],
                );
            }
            OuterSimdStep::CvtPxToF32 { dst, signed } => {
                let d = VREGS[dst as usize];
                asm.dup_gp_128(2, VT1, Reg::X0);
                load_ramp(asm, VT2);
                asm.add_v128(2, VT1, VT1, VT2);
                if signed {
                    asm.scvtf_v128(false, d, VT1);
                } else {
                    asm.ucvtf_v128(false, d, VT1);
                }
            }
            OuterSimdStep::Move { dst, src } => {
                let (d, s) = (VREGS[dst as usize], VREGS[src as usize]);
                if d != s {
                    asm.mov_16b(d, s);
                }
            }
            OuterSimdStep::F32Bin { op, dst, lhs, rhs } => {
                let (d, l, r) = (
                    VREGS[dst as usize],
                    VREGS[lhs as usize],
                    VREGS[rhs as usize],
                );
                match op {
                    FloatBinOp::Add => asm.fadd_v128(false, d, l, r),
                    FloatBinOp::Sub => asm.fsub_v128(false, d, l, r),
                    FloatBinOp::Mul => asm.fmul_v128(false, d, l, r),
                    FloatBinOp::Div => asm.fdiv_v128(false, d, l, r),
                    _ => unreachable!(),
                }
            }
            OuterSimdStep::F32Un { op, dst, src } => {
                let (d, s) = (VREGS[dst as usize], VREGS[src as usize]);
                match op {
                    FloatUnOp::Neg => asm.fneg_v128(false, d, s),
                    FloatUnOp::Abs => asm.fabs_v128(false, d, s),
                    FloatUnOp::Sqrt => asm.fsqrt_v128(false, d, s),
                    _ => unreachable!(),
                }
            }
            OuterSimdStep::BreakIf {
                cop,
                break_on_true,
                lhs,
                rhs,
                delta_after,
            } => {
                let (l, r) = (VREGS[lhs as usize], VREGS[rhs as usize]);
                let use_and = match (break_on_true, cop) {
                    (true, CmpOp::GtS) => {
                        asm.fcmgt_v128(false, VT1, l, r);
                        false
                    }
                    (true, CmpOp::GeS) => {
                        asm.fcmge_v128(false, VT1, l, r);
                        false
                    }
                    (true, CmpOp::LtS) => {
                        asm.fcmgt_v128(false, VT1, r, l);
                        false
                    }
                    (true, CmpOp::LeS) => {
                        asm.fcmge_v128(false, VT1, r, l);
                        false
                    }
                    (true, CmpOp::Eq) => {
                        asm.fcmeq_v128(false, VT1, l, r);
                        false
                    }
                    (true, CmpOp::Ne) => {
                        asm.fcmeq_v128(false, VT1, l, r);
                        true
                    }
                    (false, CmpOp::GtS) => {
                        asm.fcmgt_v128(false, VT1, l, r);
                        true
                    }
                    (false, CmpOp::GeS) => {
                        asm.fcmge_v128(false, VT1, l, r);
                        true
                    }
                    (false, CmpOp::LtS) => {
                        asm.fcmgt_v128(false, VT1, r, l);
                        true
                    }
                    (false, CmpOp::LeS) => {
                        asm.fcmge_v128(false, VT1, r, l);
                        true
                    }
                    (false, CmpOp::Eq) => {
                        asm.fcmeq_v128(false, VT1, l, r);
                        true
                    }
                    (false, CmpOp::Ne) => {
                        asm.fcmeq_v128(false, VT1, l, r);
                        false
                    }
                    _ => unreachable!(),
                };
                if use_and {
                    asm.and_16b(V_ACT, V_ACT, VT1);
                } else {
                    asm.bic_16b(V_ACT, V_ACT, VT1);
                }
                asm.umov(3, SGP1, V_ACT, 0);
                asm.umov(3, SGP2, V_ACT, 1);
                asm.orr_r(true, SGP1, SGP1, SGP2);
                asm.cbz(true, SGP1, lbl_inner_done);
                if delta_after == 1 {
                    asm.sub_v128(2, V_IT, V_IT, V_ACT);
                } else if delta_after == -1 {
                    asm.add_v128(2, V_IT, V_IT, V_ACT);
                } else if delta_after != 0 {
                    bcast_u32(asm, VT1, delta_after as u32);
                    asm.and_16b(VT1, VT1, V_ACT);
                    asm.add_v128(2, V_IT, V_IT, VT1);
                }
            }
        };

        for &st in &desc.init_steps {
            emit_step(&mut self.asm, st);
        }

        self.asm.bind(lbl_outer);
        self.asm.mov_imm32(Reg::X3, 4);
        self.asm.cmp_imm(false, Reg::X1, 4);
        self.asm.csel(false, Reg::X3, Reg::X1, Reg::X3, Cond::Lo);

        self.asm.dup_gp_128(2, VT1, Reg::X3);
        load_ramp(&mut self.asm, VT2);
        self.asm.cmgt_v128(2, V_ACT, VT1, VT2);
        self.asm.movi_zero_16b(V_IT);
        if desc.base_it != 0 {
            bcast_u32(&mut self.asm, VT1, desc.base_it as u32);
            self.asm.and_16b(VT1, VT1, V_ACT);
            self.asm.add_v128(2, V_IT, V_IT, VT1);
        }

        for &st in &desc.pre_steps {
            emit_step(&mut self.asm, st);
        }

        self.asm.mov_imm32(Reg::X4, desc.inner_trips);
        self.asm.bind(lbl_inner);
        for &st in &desc.inner_steps {
            emit_step(&mut self.asm, st);
        }
        let mut pending: Vec<(VReg, VReg)> = desc
            .backedge_copies
            .iter()
            .map(|&(d, s)| (VREGS[d as usize], VREGS[s as usize]))
            .filter(|&(d, s)| d != s)
            .collect();
        while !pending.is_empty() {
            if let Some(pos) = (0..pending.len()).find(|&i| {
                let d = pending[i].0;
                pending
                    .iter()
                    .enumerate()
                    .all(|(j, &(_, s))| j == i || s != d)
            }) {
                let (d, s) = pending.swap_remove(pos);
                self.asm.mov_16b(d, s);
            } else {
                let d0 = pending[0].0;
                self.asm.mov_16b(VT1, d0);
                for (_, s) in &mut pending {
                    if *s == d0 {
                        *s = VT1;
                    }
                }
            }
        }
        self.asm.sub_imm(false, Reg::X4, Reg::X4, 1);
        self.asm.cbnz(false, Reg::X4, lbl_inner);

        self.asm.bind(lbl_inner_done);
        for lane in 0..4u8 {
            self.asm.umov(2, SGP1, V_IT, lane);
            self.asm.add_r(false, Reg::X2, Reg::X2, SGP1);
        }
        self.asm.add_r(false, Reg::X0, Reg::X0, Reg::X3);
        self.asm.sub_r(false, Reg::X1, Reg::X1, Reg::X3);
        self.asm.cbnz(false, Reg::X1, lbl_outer);

        self.asm.bind(lbl_done);
        let d = self.gp_write_reg(res);
        if d != Reg::X2 {
            self.asm.mov_r(false, d, Reg::X2);
        }
        self.gp_commit(res, d);
    }

    pub(super) fn emit_simd_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            Op::ConstV128(idx) => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                let bytes = self.ir.v128_consts[idx as usize];
                if bytes == [0u8; 16] {
                    self.asm.movi_zero_16b(d);
                } else if bytes.iter().all(|&b| b == bytes[0]) {
                    self.asm.movi_16b_imm(d, bytes[0]);
                } else {
                    let loff = self.asm.intern_v128(bytes);
                    self.asm.adr_reloc(SGP1, A64RelocTarget::LocalRodata(loff));
                    self.asm.ldr_q_uimm(d, SGP1, 0);
                }
                self.fp_commit(r, d);
            }
            Op::MemByteSum {
                base,
                count,
                offset,
            } => {
                // Regalloc reserves FP clobbers V0..V1 (zero GP clobbers, zero CTX spills).
                // 64B/iter unrolled `uaddlp`/`uadalp` into V1.8h, widening once per 64B into V0.4s.
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                let br = self.gp_read(base, SGP1);
                self.asm.uxtw(SGP1, br);
                let cr = self.gp_read(count, SGP2);
                self.asm.uxtw(SGP2, cr);
                let lbl_zero = self.asm.new_label();
                let lbl_loop64 = self.asm.new_label();
                let lbl_tail16 = self.asm.new_label();
                let lbl_loop16 = self.asm.new_label();
                let lbl_reduce = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.cbz(false, SGP2, lbl_zero);
                if offset != 0 {
                    self.asm.mov_imm64(SGP3, offset);
                    self.asm.add_r(true, SGP1, SGP1, SGP3);
                }
                self.asm.add_r(true, SGP1, MEM_BASE_REG, SGP1); // cur
                self.asm.movi_zero_16b(VReg::V0); // 4x u32 accumulator
                self.asm.cmp_imm(true, SGP2, 64);
                self.asm.b_cond(Cond::Lo, lbl_tail16);

                self.asm.bind(lbl_loop64);
                self.asm.ldr_q_uimm(SFP1, SGP1, 0);
                self.asm.uaddlp_128(0, VReg::V1, SFP1);
                self.asm.ldr_q_uimm(SFP2, SGP1, 16);
                self.asm.uadalp_128(0, VReg::V1, SFP2);
                self.asm.ldr_q_uimm(SFP1, SGP1, 32);
                self.asm.uadalp_128(0, VReg::V1, SFP1);
                self.asm.ldr_q_uimm(SFP2, SGP1, 48);
                self.asm.uadalp_128(0, VReg::V1, SFP2);
                self.asm.uadalp_128(1, VReg::V0, VReg::V1);
                self.asm.add_imm(true, SGP1, SGP1, 64);
                self.asm.sub_imm(true, SGP2, SGP2, 64);
                self.asm.cmp_imm(true, SGP2, 64);
                self.asm.b_cond(Cond::Hs, lbl_loop64);

                self.asm.bind(lbl_tail16);
                self.asm.cmp_imm(true, SGP2, 16);
                self.asm.b_cond(Cond::Lo, lbl_reduce);
                self.asm.bind(lbl_loop16);
                self.asm.ldr_q_uimm(SFP1, SGP1, 0);
                self.asm.uaddlp_128(0, VReg::V1, SFP1);
                self.asm.uadalp_128(1, VReg::V0, VReg::V1);
                self.asm.add_imm(true, SGP1, SGP1, 16);
                self.asm.sub_imm(true, SGP2, SGP2, 16);
                self.asm.cmp_imm(true, SGP2, 16);
                self.asm.b_cond(Cond::Hs, lbl_loop16);

                self.asm.bind(lbl_reduce);
                // Sum 4x u32 lanes in V0.4s mod 2^32.
                self.asm.uaddlp_128(2, VReg::V0, VReg::V0);
                self.asm.umov(2, d, VReg::V0, 0);
                self.asm.umov(2, SGP3, VReg::V0, 2);
                self.asm.add_r(false, d, d, SGP3);
                self.asm.b(lbl_done);

                self.asm.bind(lbl_zero);
                self.asm.mov_imm32(d, 0);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::MemByteBlur3Div {
                base,
                count,
                src_off,
                dst_off,
                divisor,
            } => {
                // Regalloc reserves GP clobbers X0..X2 and FP clobbers V0..V6.
                // 16B/iter NEON `uaddl`/`uaddw` + vector multiply-shift (or `ushr`), with zero
                // over-read past `src + count + 1` and a scalar tail for non-16B counts.
                let moves = [
                    (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(base)), Ty::I32),
                    (
                        MoveLoc::Gp(Reg::X2),
                        MoveLoc::from(self.loc(count)),
                        Ty::I32,
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.uxtw(Reg::X0, Reg::X0);
                self.asm.uxtw(Reg::X2, Reg::X2);
                let lbl_done = self.asm.new_label();
                self.asm.cbz(true, Reg::X2, lbl_done);

                self.asm.add_r(true, Reg::X1, MEM_BASE_REG, Reg::X0); // dst_ptr
                if dst_off != 0 {
                    self.asm.mov_imm64(SGP1, dst_off);
                    self.asm.add_r(true, Reg::X1, Reg::X1, SGP1);
                }
                self.asm.add_r(true, Reg::X0, MEM_BASE_REG, Reg::X0); // src_ptr
                if src_off != 0 {
                    self.asm.mov_imm64(SGP1, src_off);
                    self.asm.add_r(true, Reg::X0, Reg::X0, SGP1);
                }

                let is_pow2 = divisor.is_power_of_two();
                let (magic16, shift16) = if is_pow2 {
                    (0u32, divisor.trailing_zeros() as u8)
                } else {
                    let (m, sh, add) = crate::x64::lower::magic_u(16, u64::from(divisor));
                    debug_assert!(!add);
                    (m as u32, sh as u8)
                };
                if !is_pow2 {
                    self.asm.mov_imm32(SGP1, magic16);
                    self.asm.dup_gp_128(1, VReg::V6, SGP1); // V6.8h = [magic16; 8]
                }

                let lbl_vec16 = self.asm.new_label();
                let lbl_scalar = self.asm.new_label();
                let lbl_scalar_lp = self.asm.new_label();
                self.asm.cmp_imm(true, Reg::X2, 16);
                self.asm.b_cond(Cond::Lo, lbl_scalar);

                self.asm.bind(lbl_vec16);
                self.asm.ldr_q_uimm(VReg::V0, Reg::X0, 0); // src[0..16]
                self.asm.ldrh_uimm(SGP1, Reg::X0, 16); // src[16..18]
                self.asm.ins_gp(1, VReg::V3, 0, SGP1);
                self.asm.ext_16b(VReg::V1, VReg::V0, VReg::V3, 1); // src[1..17]
                self.asm.ext_16b(VReg::V2, VReg::V0, VReg::V3, 2); // src[2..18]
                self.asm.uaddl_128(false, 0, VReg::V4, VReg::V0, VReg::V1);
                self.asm.uaddw_128(false, 0, VReg::V4, VReg::V4, VReg::V2);
                self.asm.uaddl_128(true, 0, VReg::V5, VReg::V0, VReg::V1);
                self.asm.uaddw_128(true, 0, VReg::V5, VReg::V5, VReg::V2);
                if is_pow2 {
                    if shift16 > 0 {
                        self.asm.ushr_imm_v128(1, VReg::V4, VReg::V4, shift16);
                        self.asm.ushr_imm_v128(1, VReg::V5, VReg::V5, shift16);
                    }
                    self.asm.uzp1_128(0, VReg::V0, VReg::V4, VReg::V5);
                } else {
                    let sh = 16 + shift16;
                    self.asm
                        .mull_128(true, false, 1, VReg::V0, VReg::V4, VReg::V6);
                    self.asm
                        .mull_128(true, true, 1, VReg::V1, VReg::V4, VReg::V6);
                    self.asm.ushr_imm_v128(2, VReg::V0, VReg::V0, sh);
                    self.asm.ushr_imm_v128(2, VReg::V1, VReg::V1, sh);
                    self.asm.uzp1_128(1, VReg::V4, VReg::V0, VReg::V1);
                    self.asm
                        .mull_128(true, false, 1, VReg::V0, VReg::V5, VReg::V6);
                    self.asm
                        .mull_128(true, true, 1, VReg::V1, VReg::V5, VReg::V6);
                    self.asm.ushr_imm_v128(2, VReg::V0, VReg::V0, sh);
                    self.asm.ushr_imm_v128(2, VReg::V1, VReg::V1, sh);
                    self.asm.uzp1_128(1, VReg::V5, VReg::V0, VReg::V1);
                    self.asm.uzp1_128(0, VReg::V0, VReg::V4, VReg::V5);
                }
                self.asm.str_q_uimm(VReg::V0, Reg::X1, 0);
                self.asm.add_imm(true, Reg::X0, Reg::X0, 16);
                self.asm.add_imm(true, Reg::X1, Reg::X1, 16);
                self.asm.sub_imm(true, Reg::X2, Reg::X2, 16);
                self.asm.cmp_imm(true, Reg::X2, 16);
                self.asm.b_cond(Cond::Hs, lbl_vec16);

                self.asm.bind(lbl_scalar);
                self.asm.cbz(true, Reg::X2, lbl_done);
                if !is_pow2 {
                    self.asm.mov_imm32(SGP3, magic16);
                }
                self.asm.bind(lbl_scalar_lp);
                self.asm.ldrb_uimm(SGP1, Reg::X0, 0);
                self.asm.ldrb_uimm(SGP2, Reg::X0, 1);
                self.asm.add_r(false, SGP1, SGP1, SGP2);
                self.asm.ldrb_uimm(SGP2, Reg::X0, 2);
                self.asm.add_r(false, SGP1, SGP1, SGP2);
                if !is_pow2 {
                    self.asm.mul(false, SGP1, SGP1, SGP3);
                    self.asm.lsr_imm(false, SGP1, SGP1, 16 + shift16);
                } else if shift16 > 0 {
                    self.asm.lsr_imm(false, SGP1, SGP1, shift16);
                }
                self.asm.strb_uimm(SGP1, Reg::X1, 0);
                self.asm.add_imm(true, Reg::X0, Reg::X0, 1);
                self.asm.add_imm(true, Reg::X1, Reg::X1, 1);
                self.asm.sub_imm(true, Reg::X2, Reg::X2, 1);
                self.asm.cbnz(true, Reg::X2, lbl_scalar_lp);
                self.asm.bind(lbl_done);
            }
            Op::F64AxpyLoop {
                dst,
                src,
                count,
                scale,
                is_sub,
            } => {
                // Regalloc reserves FP clobbers V0..V4 (zero GP clobbers, zero CTX scratch spills).
                // Unrolled 4-lane NEON (2x 2d, strictly non-FMA IEEE-754) + 2-lane + 1-lane tail.
                let sr = self.fp_read(scale, VReg::V0);
                self.asm.dup_elt_128(3, VReg::V0, sr, 0);
                let dr = self.gp_read(dst, SGP1);
                self.asm.uxtw(SGP1, dr);
                let sr_ptr = self.gp_read(src, SGP2);
                self.asm.uxtw(SGP2, sr_ptr);
                let cr = self.gp_read(count, SGP3);
                self.asm.uxtw(SGP3, cr);

                let lbl_done = self.asm.new_label();
                let lbl_vec4 = self.asm.new_label();
                let lbl_vec2 = self.asm.new_label();
                let lbl_tail = self.asm.new_label();
                self.asm.cbz(true, SGP3, lbl_done);

                self.asm.add_r(true, SGP1, MEM_BASE_REG, SGP1);
                self.asm.add_r(true, SGP2, MEM_BASE_REG, SGP2);

                self.asm.cmp_imm(true, SGP3, 4);
                self.asm.b_cond(Cond::Lo, lbl_vec2);

                self.asm.bind(lbl_vec4);
                self.asm.ldr_q_uimm(VReg::V1, SGP2, 0);
                self.asm.ldr_q_uimm(VReg::V2, SGP2, 16);
                self.asm.fmul_v128(true, VReg::V1, VReg::V1, VReg::V0);
                self.asm.fmul_v128(true, VReg::V2, VReg::V2, VReg::V0);
                self.asm.ldr_q_uimm(VReg::V3, SGP1, 0);
                self.asm.ldr_q_uimm(VReg::V4, SGP1, 16);
                if !is_sub {
                    self.asm.fadd_v128(true, VReg::V3, VReg::V3, VReg::V1);
                    self.asm.fadd_v128(true, VReg::V4, VReg::V4, VReg::V2);
                } else {
                    self.asm.fsub_v128(true, VReg::V3, VReg::V3, VReg::V1);
                    self.asm.fsub_v128(true, VReg::V4, VReg::V4, VReg::V2);
                }
                self.asm.str_q_uimm(VReg::V3, SGP1, 0);
                self.asm.str_q_uimm(VReg::V4, SGP1, 16);
                self.asm.add_imm(true, SGP1, SGP1, 32);
                self.asm.add_imm(true, SGP2, SGP2, 32);
                self.asm.sub_imm(true, SGP3, SGP3, 4);
                self.asm.cmp_imm(true, SGP3, 4);
                self.asm.b_cond(Cond::Hs, lbl_vec4);

                self.asm.bind(lbl_vec2);
                self.asm.cmp_imm(true, SGP3, 2);
                self.asm.b_cond(Cond::Lo, lbl_tail);
                self.asm.ldr_q_uimm(VReg::V1, SGP2, 0);
                self.asm.fmul_v128(true, VReg::V1, VReg::V1, VReg::V0);
                self.asm.ldr_q_uimm(VReg::V3, SGP1, 0);
                if !is_sub {
                    self.asm.fadd_v128(true, VReg::V3, VReg::V3, VReg::V1);
                } else {
                    self.asm.fsub_v128(true, VReg::V3, VReg::V3, VReg::V1);
                }
                self.asm.str_q_uimm(VReg::V3, SGP1, 0);
                self.asm.add_imm(true, SGP1, SGP1, 16);
                self.asm.add_imm(true, SGP2, SGP2, 16);
                self.asm.sub_imm(true, SGP3, SGP3, 2);

                self.asm.bind(lbl_tail);
                self.asm.cbz(true, SGP3, lbl_done);
                self.asm.ldr_d_uimm(VReg::V1, SGP2, 0);
                self.asm.fmul(true, VReg::V1, VReg::V1, VReg::V0);
                self.asm.ldr_d_uimm(VReg::V3, SGP1, 0);
                if !is_sub {
                    self.asm.fadd(true, VReg::V3, VReg::V3, VReg::V1);
                } else {
                    self.asm.fsub(true, VReg::V3, VReg::V3, VReg::V1);
                }
                self.asm.str_d_uimm(VReg::V3, SGP1, 0);

                self.asm.bind(lbl_done);
            }
            Op::VecElemLoop {
                kind,
                dst,
                src_a,
                src_b,
                count,
                rhs_is_scalar,
            } => {
                // Regalloc reserves clobbers X0..X3 and V0..V2.
                // X0 = dst_ptr, X1 = src_a_ptr, X2 = src_b_ptr (if array), X3 = count.
                let is8 = kind.elem_bytes() == 8;
                let size_code: u8 = if is8 { 3 } else { 2 };
                let lanes: u16 = if is8 { 2 } else { 4 };
                if rhs_is_scalar {
                    if kind.elem_ty().is_fp() {
                        let rr = self.fp_read(src_b, VReg::V0);
                        self.asm.dup_elt_128(size_code, VReg::V0, rr, 0);
                    } else {
                        let gr = self.gp_read(src_b, SGP1);
                        self.asm.dup_gp_128(size_code, VReg::V0, gr);
                    }
                    let moves = [
                        (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(dst)), Ty::I32),
                        (
                            MoveLoc::Gp(Reg::X1),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Reg::X3),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                } else {
                    let moves = [
                        (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(dst)), Ty::I32),
                        (
                            MoveLoc::Gp(Reg::X1),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Reg::X2),
                            MoveLoc::from(self.loc(src_b)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Reg::X3),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                let lbl_done = self.asm.new_label();
                self.asm.uxtw(Reg::X3, Reg::X3);
                self.asm.cbz(true, Reg::X3, lbl_done);
                self.asm.uxtw(Reg::X0, Reg::X0);
                self.asm.add_r(true, Reg::X0, MEM_BASE_REG, Reg::X0);
                self.asm.uxtw(Reg::X1, Reg::X1);
                self.asm.add_r(true, Reg::X1, MEM_BASE_REG, Reg::X1);
                if !rhs_is_scalar {
                    self.asm.uxtw(Reg::X2, Reg::X2);
                    self.asm.add_r(true, Reg::X2, MEM_BASE_REG, Reg::X2);
                }

                let lbl_vec = self.asm.new_label();
                let lbl_tail = self.asm.new_label();
                self.asm.cmp_imm(true, Reg::X3, lanes);
                self.asm.b_cond(Cond::Lo, lbl_tail);

                self.asm.bind(lbl_vec);
                self.asm.ldr_q_uimm(VReg::V1, Reg::X1, 0);
                let rhs_v = if rhs_is_scalar {
                    VReg::V0
                } else {
                    self.asm.ldr_q_uimm(VReg::V2, Reg::X2, 0);
                    self.asm.add_imm(true, Reg::X2, Reg::X2, 16);
                    VReg::V2
                };
                match kind {
                    VecElemKind::I32Add => self.asm.add_v128(2, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::I32Sub => self.asm.sub_v128(2, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::I32Mul => self.asm.mul_v128(2, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::I32And | VecElemKind::I64And => {
                        self.asm.and_16b(VReg::V1, VReg::V1, rhs_v)
                    }
                    VecElemKind::I32Or | VecElemKind::I64Or => {
                        self.asm.orr_16b(VReg::V1, VReg::V1, rhs_v)
                    }
                    VecElemKind::I32Xor | VecElemKind::I64Xor => {
                        self.asm.eor_16b(VReg::V1, VReg::V1, rhs_v)
                    }
                    VecElemKind::I64Add => self.asm.add_v128(3, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::I64Sub => self.asm.sub_v128(3, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F32Add => self.asm.fadd_v128(false, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F32Sub => self.asm.fsub_v128(false, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F32Mul => self.asm.fmul_v128(false, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F32Div => self.asm.fdiv_v128(false, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F64Add => self.asm.fadd_v128(true, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F64Sub => self.asm.fsub_v128(true, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F64Mul => self.asm.fmul_v128(true, VReg::V1, VReg::V1, rhs_v),
                    VecElemKind::F64Div => self.asm.fdiv_v128(true, VReg::V1, VReg::V1, rhs_v),
                }
                self.asm.str_q_uimm(VReg::V1, Reg::X0, 0);
                self.asm.add_imm(true, Reg::X0, Reg::X0, 16);
                self.asm.add_imm(true, Reg::X1, Reg::X1, 16);
                self.asm.sub_imm(true, Reg::X3, Reg::X3, lanes);
                self.asm.cmp_imm(true, Reg::X3, lanes);
                self.asm.b_cond(Cond::Hs, lbl_vec);

                self.asm.bind(lbl_tail);
                self.asm.cbz(true, Reg::X3, lbl_done);
                if rhs_is_scalar && !kind.elem_ty().is_fp() {
                    self.asm.umov(size_code, SGP2, VReg::V0, 0);
                }
                let lbl_sc = self.asm.new_label();
                self.asm.bind(lbl_sc);
                match kind {
                    VecElemKind::I32Add
                    | VecElemKind::I32Sub
                    | VecElemKind::I32Mul
                    | VecElemKind::I32And
                    | VecElemKind::I32Or
                    | VecElemKind::I32Xor
                    | VecElemKind::I64Add
                    | VecElemKind::I64Sub
                    | VecElemKind::I64And
                    | VecElemKind::I64Or
                    | VecElemKind::I64Xor => {
                        self.asm.ldr_uimm(is8, SGP1, Reg::X1, 0);
                        let rhs_r = if rhs_is_scalar {
                            SGP2
                        } else {
                            self.asm.ldr_uimm(is8, SGP2, Reg::X2, 0);
                            self.asm
                                .add_imm(true, Reg::X2, Reg::X2, if is8 { 8 } else { 4 });
                            SGP2
                        };
                        match kind {
                            VecElemKind::I32Add | VecElemKind::I64Add => {
                                self.asm.add_r(is8, SGP1, SGP1, rhs_r)
                            }
                            VecElemKind::I32Sub | VecElemKind::I64Sub => {
                                self.asm.sub_r(is8, SGP1, SGP1, rhs_r)
                            }
                            VecElemKind::I32Mul => self.asm.mul(false, SGP1, SGP1, rhs_r),
                            VecElemKind::I32And | VecElemKind::I64And => {
                                self.asm.and_r(is8, SGP1, SGP1, rhs_r)
                            }
                            VecElemKind::I32Or | VecElemKind::I64Or => {
                                self.asm.orr_r(is8, SGP1, SGP1, rhs_r)
                            }
                            VecElemKind::I32Xor | VecElemKind::I64Xor => {
                                self.asm.eor_r(is8, SGP1, SGP1, rhs_r)
                            }
                            _ => unreachable!(),
                        }
                        self.asm.str_uimm(is8, SGP1, Reg::X0, 0);
                    }
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => {
                        self.asm.ldr_s_uimm(VReg::V1, Reg::X1, 0);
                        let rhs_v = if rhs_is_scalar {
                            VReg::V0
                        } else {
                            self.asm.ldr_s_uimm(VReg::V2, Reg::X2, 0);
                            self.asm.add_imm(true, Reg::X2, Reg::X2, 4);
                            VReg::V2
                        };
                        match kind {
                            VecElemKind::F32Add => self.asm.fadd(false, VReg::V1, VReg::V1, rhs_v),
                            VecElemKind::F32Sub => self.asm.fsub(false, VReg::V1, VReg::V1, rhs_v),
                            VecElemKind::F32Mul => self.asm.fmul(false, VReg::V1, VReg::V1, rhs_v),
                            VecElemKind::F32Div => self.asm.fdiv(false, VReg::V1, VReg::V1, rhs_v),
                            _ => unreachable!(),
                        }
                        self.asm.str_s_uimm(VReg::V1, Reg::X0, 0);
                    }
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => {
                        self.asm.ldr_d_uimm(VReg::V1, Reg::X1, 0);
                        let rhs_v = if rhs_is_scalar {
                            VReg::V0
                        } else {
                            self.asm.ldr_d_uimm(VReg::V2, Reg::X2, 0);
                            self.asm.add_imm(true, Reg::X2, Reg::X2, 8);
                            VReg::V2
                        };
                        match kind {
                            VecElemKind::F64Add => self.asm.fadd(true, VReg::V1, VReg::V1, rhs_v),
                            VecElemKind::F64Sub => self.asm.fsub(true, VReg::V1, VReg::V1, rhs_v),
                            VecElemKind::F64Mul => self.asm.fmul(true, VReg::V1, VReg::V1, rhs_v),
                            VecElemKind::F64Div => self.asm.fdiv(true, VReg::V1, VReg::V1, rhs_v),
                            _ => unreachable!(),
                        }
                        self.asm.str_d_uimm(VReg::V1, Reg::X0, 0);
                    }
                }
                self.asm
                    .add_imm(true, Reg::X0, Reg::X0, if is8 { 8 } else { 4 });
                self.asm
                    .add_imm(true, Reg::X1, Reg::X1, if is8 { 8 } else { 4 });
                self.asm.sub_imm(true, Reg::X3, Reg::X3, 1);
                self.asm.cbnz(true, Reg::X3, lbl_sc);
                self.asm.bind(lbl_done);
            }
            Op::VecReduceLoop {
                kind,
                src_a,
                src_b,
                count,
            } => {
                // Regalloc reserves clobbers X0..X3 and V0..V2.
                // X0 = src_a_ptr, X1 = src_b_ptr (if dot) or u32 xor mask (if widen_xor), X2 = count.
                let r = res.unwrap();
                let elem_is8 = kind.elem_bytes() == 8;
                let res_is64 = kind.result_ty() == Ty::I64;
                let is_dot = matches!(kind, VecReduceKind::I32Dot);
                let is_xor = matches!(kind, VecReduceKind::I32Xor | VecReduceKind::I64Xor);
                let is_widen = matches!(
                    kind,
                    VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum
                );
                let is_widen_xor = matches!(kind, VecReduceKind::U32XorZextSum);
                let lanes: u16 = if elem_is8 { 2 } else { 4 };
                if is_dot || is_widen_xor {
                    let moves = [
                        (
                            MoveLoc::Gp(Reg::X0),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Reg::X1),
                            MoveLoc::from(self.loc(src_b)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Reg::X2),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                } else {
                    let moves = [
                        (
                            MoveLoc::Gp(Reg::X0),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Reg::X2),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                let lbl_zero = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.uxtw(Reg::X2, Reg::X2);
                self.asm.cbz(true, Reg::X2, lbl_zero);
                self.asm.uxtw(Reg::X0, Reg::X0);
                self.asm.add_r(true, Reg::X0, MEM_BASE_REG, Reg::X0);
                if is_dot {
                    self.asm.uxtw(Reg::X1, Reg::X1);
                    self.asm.add_r(true, Reg::X1, MEM_BASE_REG, Reg::X1);
                } else if is_widen_xor {
                    self.asm.dup_gp_128(2, VReg::V2, Reg::X1);
                }

                self.asm.movi_zero_16b(VReg::V0);
                let lbl_vec = self.asm.new_label();
                let lbl_red = self.asm.new_label();
                self.asm.cmp_imm(true, Reg::X2, lanes);
                self.asm.b_cond(Cond::Lo, lbl_red);

                self.asm.bind(lbl_vec);
                self.asm.ldr_q_uimm(VReg::V1, Reg::X0, 0);
                if is_dot {
                    self.asm.ldr_q_uimm(VReg::V2, Reg::X1, 0);
                    self.asm.mul_v128(2, VReg::V1, VReg::V1, VReg::V2);
                    self.asm.add_v128(2, VReg::V0, VReg::V0, VReg::V1);
                    self.asm.add_imm(true, Reg::X1, Reg::X1, 16);
                } else if is_widen {
                    if is_widen_xor {
                        self.asm.eor_16b(VReg::V1, VReg::V1, VReg::V2);
                    }
                    self.asm.uaddlp_128(2, VReg::V1, VReg::V1);
                    self.asm.add_v128(3, VReg::V0, VReg::V0, VReg::V1);
                } else if is_xor {
                    self.asm.eor_16b(VReg::V0, VReg::V0, VReg::V1);
                } else if elem_is8 {
                    self.asm.add_v128(3, VReg::V0, VReg::V0, VReg::V1);
                } else {
                    self.asm.add_v128(2, VReg::V0, VReg::V0, VReg::V1);
                }
                self.asm.add_imm(true, Reg::X0, Reg::X0, 16);
                self.asm.sub_imm(true, Reg::X2, Reg::X2, lanes);
                self.asm.cmp_imm(true, Reg::X2, lanes);
                self.asm.b_cond(Cond::Hs, lbl_vec);

                self.asm.bind(lbl_red);
                // Extract lanes into SGP1 using umov + add/eor (fully supported in A64Vm!).
                if res_is64 {
                    self.asm.umov(3, SGP1, VReg::V0, 0);
                    self.asm.umov(3, SGP2, VReg::V0, 1);
                    if is_xor {
                        self.asm.eor_r(true, SGP1, SGP1, SGP2);
                    } else {
                        self.asm.add_r(true, SGP1, SGP1, SGP2);
                    }
                } else {
                    self.asm.umov(2, SGP1, VReg::V0, 0);
                    for lane in 1u8..4 {
                        self.asm.umov(2, SGP2, VReg::V0, lane);
                        if is_xor {
                            self.asm.eor_r(false, SGP1, SGP1, SGP2);
                        } else {
                            self.asm.add_r(false, SGP1, SGP1, SGP2);
                        }
                    }
                }

                self.asm.cbz(true, Reg::X2, lbl_done);
                let lbl_sc = self.asm.new_label();
                self.asm.bind(lbl_sc);
                self.asm.ldr_uimm(elem_is8, SGP2, Reg::X0, 0);
                if is_dot {
                    self.asm.ldr_uimm(false, SGP3, Reg::X1, 0);
                    self.asm.mul(false, SGP2, SGP2, SGP3);
                    self.asm.add_r(false, SGP1, SGP1, SGP2);
                    self.asm.add_imm(true, Reg::X1, Reg::X1, 4);
                } else if is_widen {
                    if is_widen_xor {
                        self.asm.eor_r(false, SGP2, SGP2, Reg::X1);
                    }
                    self.asm.add_r(true, SGP1, SGP1, SGP2);
                } else if is_xor {
                    self.asm.eor_r(elem_is8, SGP1, SGP1, SGP2);
                } else {
                    self.asm.add_r(elem_is8, SGP1, SGP1, SGP2);
                }
                self.asm
                    .add_imm(true, Reg::X0, Reg::X0, if elem_is8 { 8 } else { 4 });
                self.asm.sub_imm(true, Reg::X2, Reg::X2, 1);
                self.asm.cbnz(true, Reg::X2, lbl_sc);
                self.asm.b(lbl_done);

                self.asm.bind(lbl_zero);
                self.asm.mov_imm64(SGP1, 0);
                self.asm.bind(lbl_done);
                self.gp_commit(r, SGP1);
            }
            Op::F64x4BinMem {
                op,
                dst,
                dst_off,
                lhs,
                lhs_off,
                rhs,
                rhs_off,
                rhs_is_splat,
            } => {
                let emit_ptr = |this: &mut Self, addr_v: Val, off: u64, out_reg: Reg| {
                    let ar = this.gp_read(addr_v, out_reg);
                    if this.ir.memory64 {
                        if ar != out_reg {
                            this.asm.mov_r(true, out_reg, ar);
                        }
                    } else {
                        this.asm.uxtw(out_reg, ar);
                    }
                    this.asm.add_r(true, out_reg, MEM_BASE_REG, out_reg);
                    if off != 0 {
                        this.asm.mov_imm64(SGP3, off);
                        this.asm.add_r(true, out_reg, out_reg, SGP3);
                    }
                };
                let emit_fop = |asm: &mut A64Asm, vd: VReg, vn: VReg, vm: VReg| match op {
                    FloatBinOp::Add => asm.fadd_v128(true, vd, vn, vm),
                    FloatBinOp::Sub => asm.fsub_v128(true, vd, vn, vm),
                    FloatBinOp::Mul => asm.fmul_v128(true, vd, vn, vm),
                    FloatBinOp::Div => asm.fdiv_v128(true, vd, vn, vm),
                    _ => unreachable!(),
                };
                // Compute both 16-byte halves BEFORE writing `dst` so partial overlap is alias-safe.
                if rhs_is_splat {
                    let rr = self.fp_read(rhs, SFP2);
                    self.asm.dup_elt_128(3, SFP2, rr, 0);
                    emit_ptr(self, lhs, lhs_off, SGP1);
                    self.asm.ldr_q_uimm(SFP1, SGP1, 0);
                    emit_fop(&mut self.asm, SFP1, SFP1, SFP2);
                    self.asm.str_q_uimm(SFP1, CTX_REG, OFF_SCRATCH_V128 as u32);
                    self.asm.ldr_q_uimm(SFP1, SGP1, 16);
                    emit_fop(&mut self.asm, SFP1, SFP1, SFP2);
                } else {
                    emit_ptr(self, lhs, lhs_off, SGP1);
                    emit_ptr(self, rhs, rhs_off, SGP2);
                    self.asm.ldr_q_uimm(SFP1, SGP1, 0);
                    self.asm.ldr_q_uimm(SFP2, SGP2, 0);
                    emit_fop(&mut self.asm, SFP1, SFP1, SFP2);
                    self.asm.str_q_uimm(SFP1, CTX_REG, OFF_SCRATCH_V128 as u32);
                    self.asm.ldr_q_uimm(SFP1, SGP1, 16);
                    self.asm.ldr_q_uimm(SFP2, SGP2, 16);
                    emit_fop(&mut self.asm, SFP1, SFP1, SFP2);
                }
                self.asm.ldr_q_uimm(SFP2, CTX_REG, OFF_SCRATCH_V128 as u32);
                emit_ptr(self, dst, dst_off, SGP1);
                self.asm.str_q_uimm(SFP2, SGP1, 0);
                self.asm.str_q_uimm(SFP1, SGP1, 16);
            }
            Op::SimdOuterLoop { desc_idx, args } => {
                self.emit_simd_outer_loop(desc_idx, args, res.unwrap());
            }
            Op::Avx2ByteMask32 {
                combine,
                mem_a,
                addr_a,
                off_a,
                checked_a,
                vec_a,
                mem_b,
                addr_b,
                off_b,
                checked_b,
                vec_b,
            } => {
                let r = res.unwrap();
                let emit_stream_ptr = |this: &mut Self,
                                       mem: u32,
                                       addr: Val,
                                       off64: u64,
                                       access_bytes: u64,
                                       checked: bool| {
                    if mem == 0 {
                        let ar = this.gp_read(addr, SGP1);
                        let guard_ok = this.layout.use_guard_pages
                            && !this.layout.memory64
                            && off64 <= u32::MAX as u64 - access_bytes;
                        let (eff_ar, eff_off) =
                            if this.layout.spectre_mitigations || (!checked && !guard_ok) {
                                this.emit_bounds_check_for_access(ar, off64, access_bytes)
                            } else {
                                (ar, off64)
                            };
                        if this.layout.memory64 || eff_off != off64 {
                            if eff_ar != SGP2 {
                                this.asm.mov_r(true, SGP2, eff_ar);
                            }
                        } else {
                            this.asm.uxtw(SGP2, eff_ar);
                        }
                        this.asm.add_r(true, SGP2, MEM_BASE_REG, SGP2);
                        if eff_off != 0 {
                            this.asm.mov_imm64(SGP3, eff_off);
                            this.asm.add_r(true, SGP2, SGP2, SGP3);
                        }
                    } else {
                        this.emit_extra_mem_ptr(mem, addr, off64, access_bytes);
                    }
                };
                for half_off in [0u64, 16u64] {
                    let acc_bytes = if half_off == 0 { 32 } else { 16 };
                    let chk_a = if half_off == 0 {
                        checked_a
                    } else {
                        !self.layout.spectre_mitigations
                    };
                    emit_stream_ptr(
                        self,
                        mem_a,
                        addr_a,
                        u64::from(off_a) + half_off,
                        acc_bytes,
                        chk_a,
                    );
                    self.asm.ldr_q_uimm(SFP1, SGP2, 0);
                    let va = self.fp_read(vec_a, SFP2);
                    emit_a64_v128_bin(&mut self.asm, 0xfd23, SFP1, SFP1, va)?;
                    if combine != ByteMaskCombine::None {
                        self.asm.str_q_uimm(SFP1, CTX_REG, OFF_SCRATCH_V128 as u32);
                        let chk_b = if half_off == 0 {
                            checked_b
                        } else {
                            !self.layout.spectre_mitigations
                        };
                        emit_stream_ptr(
                            self,
                            mem_b,
                            addr_b,
                            u64::from(off_b) + half_off,
                            acc_bytes,
                            chk_b,
                        );
                        self.asm.ldr_q_uimm(SFP1, SGP2, 0);
                        let vb = self.fp_read(vec_b, SFP2);
                        emit_a64_v128_bin(&mut self.asm, 0xfd23, SFP1, SFP1, vb)?;
                        self.asm.ldr_q_uimm(SFP2, CTX_REG, OFF_SCRATCH_V128 as u32);
                        let comb_op = match combine {
                            ByteMaskCombine::None => unreachable!(),
                            ByteMaskCombine::And => 0xfd4e,
                            ByteMaskCombine::Or => 0xfd50,
                            ByteMaskCombine::Xor => 0xfd51,
                            ByteMaskCombine::MinU => 0xfd77,
                            ByteMaskCombine::MaxU => 0xfd79,
                        };
                        emit_a64_v128_bin(&mut self.asm, comb_op, SFP1, SFP2, SFP1)?;
                    }
                    emit_a64_v128_to_i32(&mut self.asm, 0xfd64, SGP1, SFP1)?;
                    if half_off == 0 {
                        self.asm
                            .str_uimm(false, SGP1, CTX_REG, OFF_SCRATCH_TMP as u32);
                    } else {
                        self.asm.lsl_imm(false, SGP1, SGP1, 16);
                        self.asm
                            .ldr_uimm(false, SGP2, CTX_REG, OFF_SCRATCH_TMP as u32);
                        let d = self.gp_write_reg(r);
                        self.asm.orr_r(false, d, SGP2, SGP1);
                        self.gp_commit(r, d);
                    }
                }
            }
            Op::SlpWideChain { desc_idx, args } => {
                use crate::x64::ir::{WideStep, WideStepOp};
                let desc = self.ir.wide_chains[desc_idx as usize].clone();
                let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
                let dst_val = arg_vals[0];
                let load_vals = &arg_vals[1..1 + desc.n_loads as usize];
                let bcast_vals = &arg_vals[1 + desc.n_loads as usize..];
                let slot_reg = |s: u8| if s == 0 { SFP1 } else { SFP2 };
                let emit_ptr = |this: &mut Self, addr_v: Val, off: u64, out_reg: Reg| {
                    let ar = this.gp_read(addr_v, out_reg);
                    if this.ir.memory64 {
                        if ar != out_reg {
                            this.asm.mov_r(true, out_reg, ar);
                        }
                    } else {
                        this.asm.uxtw(out_reg, ar);
                    }
                    this.asm.add_r(true, out_reg, MEM_BASE_REG, out_reg);
                    if off != 0 {
                        if off < 4096 {
                            this.asm.add_imm(true, out_reg, out_reg, off as u16);
                        } else {
                            this.asm.mov_imm64(SGP3, off);
                            this.asm.add_r(true, out_reg, out_reg, SGP3);
                        }
                    }
                };
                let emit_bin =
                    |asm: &mut A64Asm, op: WideStepOp, d: VReg, l: VReg, r: VReg| match op {
                        WideStepOp::F32Add => asm.fadd_v128(false, d, l, r),
                        WideStepOp::F32Sub => asm.fsub_v128(false, d, l, r),
                        WideStepOp::F32Mul => asm.fmul_v128(false, d, l, r),
                        WideStepOp::F32Div => asm.fdiv_v128(false, d, l, r),
                        WideStepOp::F64Add => asm.fadd_v128(true, d, l, r),
                        WideStepOp::F64Sub => asm.fsub_v128(true, d, l, r),
                        WideStepOp::F64Mul => asm.fmul_v128(true, d, l, r),
                        WideStepOp::F64Div => asm.fdiv_v128(true, d, l, r),
                        WideStepOp::I32Add => asm.add_v128(2, d, l, r),
                        WideStepOp::I32Sub => asm.sub_v128(2, d, l, r),
                        WideStepOp::I32Mul => asm.mul_v128(2, d, l, r),
                        WideStepOp::I64Add => asm.add_v128(3, d, l, r),
                        WideStepOp::I64Sub => asm.sub_v128(3, d, l, r),
                        WideStepOp::VAnd => asm.and_16b(d, l, r),
                        WideStepOp::VOr => asm.orr_16b(d, l, r),
                        WideStepOp::VXor => asm.eor_16b(d, l, r),
                        WideStepOp::F32CanonNan | WideStepOp::F64CanonNan => {
                            let is64 = matches!(op, WideStepOp::F64CanonNan);
                            asm.fcmeq_v128(is64, VReg::V0, l, l);
                            asm.bsl_16b(VReg::V0, l, r);
                            if d != VReg::V0 {
                                asm.mov_16b(d, VReg::V0);
                            }
                        }
                        WideStepOp::F32Madd
                        | WideStepOp::F32Nmadd
                        | WideStepOp::F64Madd
                        | WideStepOp::F64Nmadd => unreachable!(),
                    };
                let run_chunk = |this: &mut Self, c: u64| {
                    let delta = c * 16;
                    for &step in &desc.steps {
                        match step {
                            WideStep::Load {
                                dst_slot,
                                load_idx,
                                offset,
                            } => {
                                emit_ptr(
                                    this,
                                    load_vals[load_idx as usize],
                                    u64::from(offset) + delta,
                                    SGP1,
                                );
                                this.asm.ldr_q_uimm(slot_reg(dst_slot), SGP1, 0);
                            }
                            WideStep::Broadcast {
                                dst_slot,
                                bcast_idx,
                            } => {
                                let d = slot_reg(dst_slot);
                                let br = this.fp_read(bcast_vals[bcast_idx as usize], d);
                                if br != d {
                                    this.asm.mov_16b(d, br);
                                }
                            }
                            WideStep::Bin {
                                op,
                                dst_slot,
                                lhs_slot,
                                rhs_slot,
                            } => {
                                emit_bin(
                                    &mut this.asm,
                                    op,
                                    slot_reg(dst_slot),
                                    slot_reg(lhs_slot),
                                    slot_reg(rhs_slot),
                                );
                            }
                            WideStep::BinMem {
                                op,
                                dst_slot,
                                lhs_slot,
                                load_idx,
                                offset,
                            } => {
                                emit_ptr(
                                    this,
                                    load_vals[load_idx as usize],
                                    u64::from(offset) + delta,
                                    SGP1,
                                );
                                this.asm.ldr_q_uimm(VReg::V0, SGP1, 0);
                                emit_bin(
                                    &mut this.asm,
                                    op,
                                    slot_reg(dst_slot),
                                    slot_reg(lhs_slot),
                                    VReg::V0,
                                );
                            }
                            WideStep::TerMem {
                                op,
                                acc_slot,
                                a_slot,
                                load_idx,
                                offset,
                            } => {
                                emit_ptr(
                                    this,
                                    load_vals[load_idx as usize],
                                    u64::from(offset) + delta,
                                    SGP1,
                                );
                                this.asm.ldr_q_uimm(VReg::V0, SGP1, 0);
                                let acc = slot_reg(acc_slot);
                                let ar = slot_reg(a_slot);
                                match op {
                                    WideStepOp::F32Madd => {
                                        this.asm.fmla_v128(false, acc, ar, VReg::V0)
                                    }
                                    WideStepOp::F32Nmadd => {
                                        this.asm.fmls_v128(false, acc, ar, VReg::V0)
                                    }
                                    WideStepOp::F64Madd => {
                                        this.asm.fmla_v128(true, acc, ar, VReg::V0)
                                    }
                                    WideStepOp::F64Nmadd => {
                                        this.asm.fmls_v128(true, acc, ar, VReg::V0)
                                    }
                                    _ => unreachable!(),
                                }
                            }
                        }
                    }
                };
                if desc.buffer_all_loads {
                    // `chunks == 2`: compute both chunks before storing either (overlap-exact).
                    run_chunk(self, 0);
                    self.asm.str_q_uimm(
                        slot_reg(desc.result_slot),
                        CTX_REG,
                        OFF_SCRATCH_V128 as u32,
                    );
                    run_chunk(self, 1);
                    self.asm
                        .ldr_q_uimm(VReg::V0, CTX_REG, OFF_SCRATCH_V128 as u32);
                    emit_ptr(self, dst_val, u64::from(desc.dst_off), SGP1);
                    self.asm.str_q_uimm(VReg::V0, SGP1, 0);
                    self.asm.str_q_uimm(slot_reg(desc.result_slot), SGP1, 16);
                } else {
                    for j in 0..u64::from(desc.chunks) {
                        let c = if desc.descending {
                            u64::from(desc.chunks) - 1 - j
                        } else {
                            j
                        };
                        run_chunk(self, c);
                        emit_ptr(self, dst_val, u64::from(desc.dst_off) + c * 16, SGP1);
                        self.asm.str_q_uimm(slot_reg(desc.result_slot), SGP1, 0);
                    }
                }
            }
            Op::V128Splat { kind, val } => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                match kind {
                    SimdSplatKind::I8x16 => {
                        let v = self.gp_read(val, SGP1);
                        self.asm.dup_gp_128(0, d, v);
                    }
                    SimdSplatKind::I16x8 => {
                        let v = self.gp_read(val, SGP1);
                        self.asm.dup_gp_128(1, d, v);
                    }
                    SimdSplatKind::I32x4 => {
                        let v = self.gp_read(val, SGP1);
                        self.asm.dup_gp_128(2, d, v);
                    }
                    SimdSplatKind::I64x2 => {
                        let v = self.gp_read(val, SGP1);
                        self.asm.dup_gp_128(3, d, v);
                    }
                    SimdSplatKind::F32x4 => {
                        let v = self.fp_read(val, SFP1);
                        self.asm.dup_elt_128(2, d, v, 0);
                    }
                    SimdSplatKind::F64x2 => {
                        let v = self.fp_read(val, SFP1);
                        self.asm.dup_elt_128(3, d, v, 0);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::V128ExtractLane { kind, v, lane } => {
                let r = res.unwrap();
                let vr = self.fp_read(v, SFP1);
                match kind {
                    SimdLaneKind::I8x16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.smov(false, 0, d, vr, lane);
                        self.gp_commit(r, d);
                    }
                    SimdLaneKind::I8x16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.umov(0, d, vr, lane);
                        self.gp_commit(r, d);
                    }
                    SimdLaneKind::I16x8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.smov(false, 1, d, vr, lane);
                        self.gp_commit(r, d);
                    }
                    SimdLaneKind::I16x8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.umov(1, d, vr, lane);
                        self.gp_commit(r, d);
                    }
                    SimdLaneKind::I32x4 => {
                        let d = self.gp_write_reg(r);
                        self.asm.umov(2, d, vr, lane);
                        self.gp_commit(r, d);
                    }
                    SimdLaneKind::I64x2 => {
                        let d = self.gp_write_reg(r);
                        self.asm.umov(3, d, vr, lane);
                        self.gp_commit(r, d);
                    }
                    SimdLaneKind::F32x4 => {
                        let d = self.fp_write_reg(r);
                        if lane == 0 {
                            self.asm.fmov_fp(false, d, vr);
                        } else {
                            self.asm.ins_elt(2, d, 0, vr, lane);
                        }
                        self.fp_commit(r, d);
                    }
                    SimdLaneKind::F64x2 => {
                        let d = self.fp_write_reg(r);
                        if lane == 0 {
                            self.asm.fmov_fp(true, d, vr);
                        } else {
                            self.asm.ins_elt(3, d, 0, vr, lane);
                        }
                        self.fp_commit(r, d);
                    }
                }
            }
            Op::V128ReplaceLane { kind, v, x, lane } => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                let vr = self.fp_read(v, SFP1);
                match kind {
                    SimdLaneKind::I8x16S | SimdLaneKind::I8x16U => {
                        let xr = self.gp_read(x, SGP1);
                        self.asm.mov_16b(d, vr);
                        self.asm.ins_gp(0, d, lane, xr);
                    }
                    SimdLaneKind::I16x8S | SimdLaneKind::I16x8U => {
                        let xr = self.gp_read(x, SGP1);
                        self.asm.mov_16b(d, vr);
                        self.asm.ins_gp(1, d, lane, xr);
                    }
                    SimdLaneKind::I32x4 => {
                        let xr = self.gp_read(x, SGP1);
                        self.asm.mov_16b(d, vr);
                        self.asm.ins_gp(2, d, lane, xr);
                    }
                    SimdLaneKind::I64x2 => {
                        let xr = self.gp_read(x, SGP1);
                        self.asm.mov_16b(d, vr);
                        self.asm.ins_gp(3, d, lane, xr);
                    }
                    SimdLaneKind::F32x4 => {
                        let xr = self.fp_read(x, SFP2);
                        let src_x = if d == xr {
                            self.asm.fmov_fp(false, SFP2, xr);
                            SFP2
                        } else {
                            xr
                        };
                        self.asm.mov_16b(d, vr);
                        self.asm.ins_elt(2, d, lane, src_x, 0);
                    }
                    SimdLaneKind::F64x2 => {
                        let xr = self.fp_read(x, SFP2);
                        let src_x = if d == xr {
                            self.asm.fmov_fp(true, SFP2, xr);
                            SFP2
                        } else {
                            xr
                        };
                        self.asm.mov_16b(d, vr);
                        self.asm.ins_elt(3, d, lane, src_x, 0);
                    }
                }
                self.fp_commit(r, d);
            }
            Op::V128Shuffle { a, b, lanes_idx } => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let br = self.fp_read(b, SFP2);
                let d = self.fp_write_reg(r);
                let lanes = self.ir.v128_consts[lanes_idx as usize];
                emit_a64_v128_shuffle(&mut self.asm, d, ar, br, &lanes);
                self.fp_commit(r, d);
            }
            Op::V128ToI32 { op: top, a } => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.gp_write_reg(r);
                emit_a64_v128_to_i32(&mut self.asm, top, d, ar)?;
                self.gp_commit(r, d);
            }
            Op::V128Un { op: uop, a } => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let d = self.fp_write_reg(r);
                emit_a64_v128_un(&mut self.asm, uop, d, ar)?;
                self.fp_commit(r, d);
            }
            Op::V128Bin { op: bop, a, b } => {
                let r = res.unwrap();
                let ar = self.fp_read(a, SFP1);
                let br = self.fp_read(b, SFP2);
                let d = self.fp_write_reg(r);
                emit_a64_v128_bin(&mut self.asm, bop, d, ar, br)?;
                self.fp_commit(r, d);
            }
            Op::V128Shift { op: sop, v, shift } => {
                let r = res.unwrap();
                let vr = self.fp_read(v, SFP1);
                let d = self.fp_write_reg(r);
                let const_shift = match self.loc(shift) {
                    A64Loc::Remat(A64RematConst::I32(c)) => Some(c),
                    _ => self.const_i32_val(shift),
                };
                if let Some(c) = const_shift {
                    emit_a64_v128_shift_imm(&mut self.asm, sop, d, vr, c)?;
                } else {
                    let sr = self.gp_read(shift, SGP1);
                    emit_a64_v128_shift(&mut self.asm, sop, d, vr, sr)?;
                }
                self.fp_commit(r, d);
            }
            _ => unreachable!("expected simd IR op"),
        }
        Ok(())
    }

    pub(super) fn emit_v128_fma(&mut self, res: Option<Val>, op: u16, a: Val, b: Val, c: Val) {
        // Wasm 3.0 relaxed FMA: `±(a * b) + c` via single-instruction ARMv8 NEON `fmla`/`fmls`!
        let r = res.unwrap();
        let is64 = op >= 0xfa07;
        let is_neg = (op & 1) == 0;
        let d = self.fp_write_reg(r);
        if d != SFP1 && d != SFP2 {
            // Save `a`/`b` out of `d` BEFORE placing `c` into `d` (handles `d == a` or `d == b` cleanly).
            let ar = self.fp_read(a, SFP1);
            let a_use = if ar == d {
                self.asm.mov_16b(SFP1, ar);
                SFP1
            } else {
                ar
            };
            let br = self.fp_read(b, SFP2);
            let b_use = if br == d {
                self.asm.mov_16b(SFP2, br);
                SFP2
            } else {
                br
            };
            match self.loc(c) {
                A64Loc::Fp(v) => {
                    if v != d {
                        self.asm.mov_16b(d, v);
                    }
                }
                A64Loc::Spill(off) => {
                    emit_load_off(&mut self.asm, Ty::V128, None, Some(d), Reg::SP, off, SGP3);
                }
                A64Loc::Gp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => {
                    unreachable!()
                }
            }
            if is_neg {
                self.asm.fmls_v128(is64, d, a_use, b_use);
            } else {
                self.asm.fmla_v128(is64, d, a_use, b_use);
            }
        } else {
            // Spilled destination (`d == SFP1`): save `a` in `[CTX + OFF_SCRATCH_V128]` if `ar == SFP1`
            // so loading `c` into `SFP1` never clobbers `a` or `b`.
            let ar = self.fp_read(a, SFP1);
            let a_in_tmp = ar == SFP1;
            if a_in_tmp {
                self.asm
                    .str_q_uimm(ar, CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32);
            }
            let br = self.fp_read(b, SFP2);
            let b_in_tmp = br == SFP2;
            let cr = self.fp_read(c, SFP1);
            if cr != d {
                self.asm.mov_16b(d, cr);
            }
            if a_in_tmp {
                if b_in_tmp {
                    // Both `a` and `b` were spilled (`b` is already in `SFP2`, `a` is in `tmp`, `d == SFP1` holds `c`).
                    // Move `c` (`d`) to a temp? Wait: we only have `SFP1`, `SFP2`, `tmp`:
                    // Compute `SFP2 = a * b` isn't single-round FMA! Instead stash `c` on stack or save `b` into `X16:X17`!
                    self.asm.umov(3, SGP1, SFP2, 0);
                    self.asm.umov(3, SGP2, SFP2, 1);
                    self.asm
                        .ldr_q_uimm(SFP2, CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32); // SFP2 = a
                    // Stash `a`? Wait: we still need `b` in a VReg for `fmla(d, a, b)`.
                    // Move `SFP2` (`a`) -> `tmp` isn't helpful; we have `d` (`SFP1` = c), `SFP2` = a, `X16:X17` = b.
                    // Use `str_q` of `c` (`SFP1`)? We only have 2 scratch VRegs (`SFP1`/`SFP2`) so we can't hold 3 spilled operands in 2 VRegs!
                    // Save a callee-free scratch VReg (`V0`) into `[CTX + OFF_SCRATCH_V128]` after reading `a` into `V0`!
                    // Even simpler: save `V0` to `X16:X17`, load `a` from `tmp` into `V0`, reload `b`? Wait `SGP1/SGP2` already hold `b`!
                    // Cleanest 6-insn sequence: save `V0` into `[CTX+OFF_SCRATCH_V128]` after loading `a` into `SFP2` (`b` is in `SGP1:SGP2`):
                    // 1. `SFP2` holds `a` (loaded above!)
                    // 2. `str_q(V0, CTX+tmp)` -> saves `V0`!
                    // 3. `ins_gp(3, V0, 0, SGP1); ins_gp(3, V0, 1, SGP2)` -> `V0 = b`!
                    // 4. `fmla/fmls(d (=SFP1=c), SFP2 (=a), V0 (=b))`!
                    // 5. `ldr_q(V0, CTX+tmp)` -> restores `V0`!
                    self.asm
                        .str_q_uimm(VReg(0), CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32);
                    self.asm.ins_gp(3, VReg(0), 0, SGP1);
                    self.asm.ins_gp(3, VReg(0), 1, SGP2);
                    if is_neg {
                        self.asm.fmls_v128(is64, d, SFP2, VReg(0));
                    } else {
                        self.asm.fmla_v128(is64, d, SFP2, VReg(0));
                    }
                    self.asm
                        .ldr_q_uimm(VReg(0), CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32);
                } else {
                    // `br` is an allocated register (`!= SFP1`, `!= SFP2`), `a` is in `tmp`, `d == SFP1` holds `c`:
                    self.asm
                        .ldr_q_uimm(SFP2, CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32);
                    if is_neg {
                        self.asm.fmls_v128(is64, d, SFP2, br);
                    } else {
                        self.asm.fmla_v128(is64, d, SFP2, br);
                    }
                }
            } else if is_neg {
                self.asm.fmls_v128(is64, d, ar, br);
            } else {
                self.asm.fmla_v128(is64, d, ar, br);
            }
        }
        self.fp_commit(r, d);
    }

    pub(super) fn emit_v128_bitselect(&mut self, res: Option<Val>, a: Val, b: Val, c: Val) {
        // v128.bitselect(a, b, c) = (a & c) | (b & ~c) = bsl(c, a, b)
        let r = res.unwrap();
        let d = self.fp_write_reg(r);
        if d != SFP1 && d != SFP2 {
            // `d` is a real FP register: save `a`/`b` out of `d` BEFORE placing `c` into `d`.
            let ar = self.fp_read(a, SFP1);
            let a_use = if ar == d {
                self.asm.mov_16b(SFP1, ar);
                SFP1
            } else {
                ar
            };
            let br = self.fp_read(b, SFP2);
            let b_use = if br == d {
                self.asm.mov_16b(SFP2, br);
                SFP2
            } else {
                br
            };
            match self.loc(c) {
                A64Loc::Fp(v) => {
                    if v != d {
                        self.asm.mov_16b(d, v);
                    }
                }
                A64Loc::Spill(off) => {
                    emit_load_off(&mut self.asm, Ty::V128, None, Some(d), Reg::SP, off, SGP3);
                }
                A64Loc::Gp(_) | A64Loc::Remat(_) | A64Loc::RematAddr { .. } => {
                    unreachable!()
                }
            }
            self.asm.bsl_16b(d, a_use, b_use);
        } else {
            // Spilled destination (`d == SFP1`): evaluate `(a & c) | (b & ~c)` using only
            // `SFP1`, `SFP2`, and `[CTX_REG + OFF_SCRATCH_V128]` so arbitrary spill/alias
            // combinations never overwrite an operand or live FP register.
            let ar = self.fp_read(a, SFP1);
            let cr = self.fp_read(c, SFP2);
            self.asm.and_16b(SFP1, ar, cr);
            self.asm
                .str_q_uimm(SFP1, CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32);
            let br = self.fp_read(b, SFP1);
            self.asm.bic_16b(SFP1, br, cr);
            self.asm
                .ldr_q_uimm(SFP2, CTX_REG, crate::x64::OFF_SCRATCH_V128 as u32);
            self.asm.orr_16b(d, SFP1, SFP2);
        }
        self.fp_commit(r, d);
    }
}
