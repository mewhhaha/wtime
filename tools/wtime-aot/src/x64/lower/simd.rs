//! SIMD instructions, vectorized loops, and wide SLP chains.

use super::magic_u;
use super::moves::{MoveLoc, emit_parallel_moves};
use super::{Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2};
use crate::x64::OFF_SCRATCH_TMP;
use crate::x64::asm::{Asm, Cond, Gp, Mem, RelocTarget, Xmm};
use crate::x64::ir::{
    ByteMaskCombine, FloatBinOp, Op, Ty, Val, ValRange, VecElemKind, VecReduceKind,
};
use crate::x64::regalloc::{Loc, RematConst};

pub(super) fn paired_root_inputs(
    first: crate::x64::ir::Inst,
    second: crate::x64::ir::Inst,
) -> Option<(Val, Val)> {
    match (first.op, second.op) {
        (Op::V128Un { op: 0xfdef, a }, Op::V128Un { op: 0xfdef, a: b }) if first.res != Some(b) => {
            Some((a, b))
        }
        _ => None,
    }
}

impl<'a> Lower<'a> {
    pub(super) fn emit_simd_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            Op::MemByteSum {
                base,
                count,
                offset,
            } => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                let br = self.gp_read(base, SCRATCH_GP1);
                if br != SCRATCH_GP1 {
                    self.asm.mov_rr(false, SCRATCH_GP1, br);
                }
                let cr = self.gp_read(count, SCRATCH_GP2);
                if cr != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, cr);
                }
                let lbl_zero = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.test_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, lbl_zero);

                // Compute `SCRATCH_GP1 = R14 + base + offset`, `SCRATCH_GP2 = SCRATCH_GP1 + count`.
                if offset != 0 {
                    if let Ok(disp) = i32::try_from(offset) {
                        self.asm
                            .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, disp));
                    } else {
                        self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP2);
                        self.asm.mov_ri64(SCRATCH_GP2, offset);
                        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.movq_rx(SCRATCH_GP2, SCRATCH_FP1);
                    }
                }
                self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);

                // Preserve `Xmm0` in `ctx->scratch_v128` (16B) so we have a dedicated zero vector register.
                self.asm.movdqu_mx(
                    Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                    Xmm::Xmm0,
                );

                if self.isa.has_avx512 {
                    self.asm.vpxord_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxord_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    let lbl_loop128 = self.asm.new_label();
                    let lbl_after128 = self.asm.new_label();
                    let lbl_after64 = self.asm.new_label();
                    let lbl_after32 = self.asm.new_label();
                    let lbl_after16 = self.asm.new_label();

                    // 128-byte unrolled AVX-512 main loop (`cur <= end - 128`).
                    self.asm.sub_ri(true, SCRATCH_GP2, 128);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after128);
                    self.asm.mark_align32(lbl_loop128);
                    self.asm.bind(lbl_loop128);
                    self.asm
                        .vpsadbw_zzm(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .vpsadbw_zzm(SCRATCH_FP2, Xmm::Xmm0, Mem::base_disp(SCRATCH_GP1, 64));
                    self.asm.vpaddq_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 128);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::Be, lbl_loop128);

                    self.asm.bind(lbl_after128);
                    // Optional 64-byte chunk (`cur <= end - 64`).
                    self.asm.add_ri(true, SCRATCH_GP2, 64);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after64);
                    self.asm
                        .vpsadbw_zzm(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_zzz(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 64);

                    self.asm.bind(lbl_after64);
                    self.asm.vextracti64x4_yz(SCRATCH_FP2, SCRATCH_FP1, 1);
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);

                    // Optional 32-byte chunk (`cur <= end - 32`).
                    self.asm.add_ri(true, SCRATCH_GP2, 32);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after32);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 32);

                    self.asm.bind(lbl_after32);
                    self.asm.vextracti128_xy(SCRATCH_FP2, SCRATCH_FP1, 1);
                    self.asm.vzeroupper();
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    // Optional 16-byte chunk (`cur <= end - 16`).
                    self.asm.add_ri(true, SCRATCH_GP2, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after16);
                    self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm.psadbw(SCRATCH_FP2, Xmm::Xmm0);
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    self.asm.bind(lbl_after16);
                } else if self.isa.has_avx2 {
                    self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    let lbl_loop64 = self.asm.new_label();
                    let lbl_after64 = self.asm.new_label();
                    let lbl_after32 = self.asm.new_label();
                    let lbl_after16 = self.asm.new_label();

                    // 64-byte unrolled AVX2 main loop (`cur <= end - 64`).
                    self.asm.sub_ri(true, SCRATCH_GP2, 64);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after64);
                    self.asm.mark_align32(lbl_loop64);
                    self.asm.bind(lbl_loop64);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base_disp(SCRATCH_GP1, 32));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 64);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::Be, lbl_loop64);

                    self.asm.bind(lbl_after64);
                    // Optional 32-byte chunk (`cur <= end - 32`).
                    self.asm.add_ri(true, SCRATCH_GP2, 32);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after32);
                    self.asm
                        .vpsadbw_yym(SCRATCH_FP2, Xmm::Xmm0, Mem::base(SCRATCH_GP1));
                    self.asm.vpaddq_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 32);

                    self.asm.bind(lbl_after32);
                    self.asm.vextracti128_xy(SCRATCH_FP2, SCRATCH_FP1, 1);
                    self.asm.vzeroupper();
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    // Optional 16-byte chunk (`cur <= end - 16`; `Xmm0` lower 128 bits are still 0).
                    self.asm.add_ri(true, SCRATCH_GP2, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::A, lbl_after16);
                    self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm.psadbw(SCRATCH_FP2, Xmm::Xmm0);
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);

                    self.asm.bind(lbl_after16);
                } else {
                    self.asm.pxor(Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.pxor(SCRATCH_FP1, SCRATCH_FP1);
                    let lbl_loop16 = self.asm.new_label();
                    self.asm.mark_align32(lbl_loop16);
                    self.asm.bind(lbl_loop16);
                    self.asm.movdqu_xm(SCRATCH_FP2, Mem::base(SCRATCH_GP1));
                    self.asm.psadbw(SCRATCH_FP2, Xmm::Xmm0);
                    self.asm.paddq(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm.add_ri(true, SCRATCH_GP1, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::B, lbl_loop16);
                }

                // Restore `Xmm0` and horizontally sum both 64-bit lanes mod `2^32`.
                self.asm.movdqu_xm(
                    Xmm::Xmm0,
                    Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                );
                self.asm.pshufd(SCRATCH_FP2, SCRATCH_FP1, 0xee);
                self.asm.paddd(SCRATCH_FP1, SCRATCH_FP2);
                self.asm.movd_rx(d, SCRATCH_FP1);
                self.asm.jmp(lbl_done);

                self.asm.bind(lbl_zero);
                self.asm.xor_rr(false, d, d);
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
                let delta = i32::try_from(dst_off as i128 - src_off as i128)
                    .map_err(|_| "x64: MemByteBlur3Div delta exceeds i32")?;
                let br = self.gp_read(base, SCRATCH_GP1);
                if br != SCRATCH_GP1 {
                    self.asm.mov_rr(false, SCRATCH_GP1, br);
                }
                let cr = self.gp_read(count, SCRATCH_GP2);
                if cr != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, cr);
                }
                let lbl_done = self.asm.new_label();
                self.asm.test_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, lbl_done);

                // `SCRATCH_GP1 = R14 + base + src_off`, `SCRATCH_GP2 = SCRATCH_GP1 + count`.
                if src_off != 0 {
                    if let Ok(disp) = i32::try_from(src_off) {
                        self.asm
                            .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, disp));
                    } else {
                        self.asm.movq_xr(SCRATCH_FP1, SCRATCH_GP2);
                        self.asm.mov_ri64(SCRATCH_GP2, src_off);
                        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.movq_rx(SCRATCH_GP2, SCRATCH_FP1);
                    }
                }
                self.asm.add_rr(true, SCRATCH_GP1, Gp::R14);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);

                let is_pow2 = divisor.is_power_of_two();
                let (magic16, shift16) = if is_pow2 {
                    (0u16, divisor.trailing_zeros() as u8)
                } else {
                    let (m, sh, add) = magic_u(16, u64::from(divisor));
                    debug_assert!(!add);
                    (m as u16, sh as u8)
                };

                // Preserve `Xmm0` in `ctx->scratch_v128` for splatted magic constant.
                if !is_pow2 {
                    self.asm.movdqu_mx(
                        Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                        Xmm::Xmm0,
                    );
                    let mut splat = [0u8; 16];
                    for chunk in splat.as_chunks_mut::<2>().0 {
                        *chunk = magic16.to_le_bytes();
                    }
                    let loff = self.asm.add_local_rodata(16, &splat);
                    self.asm
                        .movdqu_rip(Xmm::Xmm0, RelocTarget::LocalRodata(loff));
                }

                if self.isa.has_avx2 {
                    if !is_pow2 {
                        self.asm.vpbroadcastw_yx(Xmm::Xmm0, Xmm::Xmm0);
                    }
                    let lbl_loop16 = self.asm.new_label();
                    self.asm.mark_align32(lbl_loop16);
                    self.asm.bind(lbl_loop16);
                    self.asm.vpmovzxbw_ym(SCRATCH_FP1, Mem::base(SCRATCH_GP1));
                    self.asm
                        .vpmovzxbw_ym(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 1));
                    self.asm.vpaddw_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .vpmovzxbw_ym(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 2));
                    self.asm.vpaddw_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                    if !is_pow2 {
                        self.asm.vpmulhuw_yyy(SCRATCH_FP1, SCRATCH_FP1, Xmm::Xmm0);
                    }
                    if shift16 > 0 {
                        self.asm.vpsrlw_yyi(SCRATCH_FP1, SCRATCH_FP1, shift16);
                    }
                    self.asm
                        .vpackuswb_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP1);
                    self.asm.vpermq_yyi(SCRATCH_FP1, SCRATCH_FP1, 0xd8);
                    self.asm
                        .vmovdqu_mx(Mem::base_disp(SCRATCH_GP1, delta), SCRATCH_FP1);
                    self.asm.add_ri(true, SCRATCH_GP1, 16);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::B, lbl_loop16);
                    self.asm.vzeroupper();
                } else {
                    // Portable SSE4.1 (x86-64-v2) 8 output bytes/iter fallback!
                    let lbl_loop8 = self.asm.new_label();
                    self.asm.mark_align16(lbl_loop8);
                    self.asm.bind(lbl_loop8);
                    self.asm.pmovzxbw_xm(SCRATCH_FP1, Mem::base(SCRATCH_GP1));
                    self.asm
                        .pmovzxbw_xm(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 1));
                    self.asm.paddw(SCRATCH_FP1, SCRATCH_FP2);
                    self.asm
                        .pmovzxbw_xm(SCRATCH_FP2, Mem::base_disp(SCRATCH_GP1, 2));
                    self.asm.paddw(SCRATCH_FP1, SCRATCH_FP2);
                    if !is_pow2 {
                        self.asm.pmulhuw(SCRATCH_FP1, Xmm::Xmm0);
                    }
                    if shift16 > 0 {
                        self.asm.psrlw_imm(SCRATCH_FP1, shift16);
                    }
                    self.asm.packuswb(SCRATCH_FP1, SCRATCH_FP1);
                    self.asm
                        .movsd_mx(Mem::base_disp(SCRATCH_GP1, delta), SCRATCH_FP1);
                    self.asm.add_ri(true, SCRATCH_GP1, 8);
                    self.asm.cmp_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.jcc(Cond::B, lbl_loop8);
                }

                if !is_pow2 {
                    self.asm.movdqu_xm(
                        Xmm::Xmm0,
                        Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                    );
                }
                self.asm.bind(lbl_done);
            }
            Op::F64AxpyLoop {
                dst,
                src,
                count,
                scale,
                is_sub,
            } => {
                // Read `scale` into non-allocatable `SCRATCH_FP2` BEFORE clobbering `Xmm0..Xmm2`,
                // and move `(dst, src, count)` into `(Rax, Rdx, Rcx)` via cycle-safe parallel moves.
                let sr_scale = self.fp_read(scale, SCRATCH_FP2);
                if sr_scale != SCRATCH_FP2 {
                    self.asm.movaps_rr(SCRATCH_FP2, sr_scale);
                }
                let moves = [
                    (MoveLoc::Gp(Gp::Rax), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (
                        MoveLoc::Gp(Gp::Rcx),
                        MoveLoc::from(self.loc(count)),
                        Ty::I32,
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                // Zero-extend 32-bit offsets & count into 64-bit registers.
                self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                self.asm.mov_rr(false, Gp::Rcx, Gp::Rcx);

                let lbl_done = self.asm.new_label();
                self.asm.test_rr(false, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);

                self.asm.add_rr(true, Gp::Rax, Gp::R14);
                self.asm.add_rr(true, Gp::Rdx, Gp::R14);

                if self.isa.has_avx512 {
                    // 2× unrolled 512-bit AVX-512 main loop (16× f64 = 128 B/iter) + 8 + 4 + scalar tail.
                    self.asm.vbroadcastsd_zx(Xmm::Xmm0, SCRATCH_FP2);
                    let lbl_vec16 = self.asm.new_label();
                    let lbl_vec8 = self.asm.new_label();
                    let lbl_vec4 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, 16);
                    self.asm.jcc(Cond::B, lbl_vec8);

                    self.asm.mark_align32(lbl_vec16);
                    self.asm.bind(lbl_vec16);
                    self.asm
                        .vmulpd_zzm(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    self.asm
                        .vmulpd_zzm(Xmm::Xmm2, Xmm::Xmm0, Mem::base_disp(Gp::Rdx, 64));
                    if !is_sub {
                        self.asm
                            .vaddpd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                        self.asm
                            .vaddpd_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rax, 64));
                    } else {
                        self.asm.vmovupd_zm(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_zzz(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                        self.asm
                            .vmovupd_zm(SCRATCH_FP1, Mem::base_disp(Gp::Rax, 64));
                        self.asm.vsubpd_zzz(Xmm::Xmm2, SCRATCH_FP1, Xmm::Xmm2);
                    }
                    self.asm.vmovupd_mz(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.vmovupd_mz(Mem::base_disp(Gp::Rax, 64), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 128);
                    self.asm.add_ri(true, Gp::Rax, 128);
                    self.asm.sub_ri(true, Gp::Rcx, 16);
                    self.asm.cmp_ri(true, Gp::Rcx, 16);
                    self.asm.jcc(Cond::Ae, lbl_vec16);

                    self.asm.bind(lbl_vec8);
                    self.asm.cmp_ri(true, Gp::Rcx, 8);
                    self.asm.jcc(Cond::B, lbl_vec4);
                    self.asm
                        .vmulpd_zzm(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    if !is_sub {
                        self.asm
                            .vaddpd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                    } else {
                        self.asm.vmovupd_zm(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_zzz(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.vmovupd_mz(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, 8);

                    self.asm.bind(lbl_vec4);
                    self.asm.cmp_ri(true, Gp::Rcx, 4);
                    self.asm.jcc(Cond::B, lbl_tail);
                    self.asm
                        .vmulpd_yym(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    if !is_sub {
                        self.asm
                            .vaddpd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                    } else {
                        self.asm.vmovupd_ym(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_yyy(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.vmovupd_my(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, 4);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                    self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                    self.asm.jcc(Cond::E, lbl_done);
                    let lbl_sc = self.asm.new_label();
                    self.asm.bind(lbl_sc);
                    self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.vmulsd_xxx(Xmm::Xmm1, Xmm::Xmm1, SCRATCH_FP2);
                    self.asm.movsd_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.vaddsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.vsubsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movsd_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 8);
                    self.asm.add_ri(true, Gp::Rax, 8);
                    self.asm.sub_ri(true, Gp::Rcx, 1);
                    self.asm.jcc(Cond::Ne, lbl_sc);
                } else if self.isa.has_avx2 {
                    self.asm.vbroadcastsd_yx(Xmm::Xmm0, SCRATCH_FP2);
                    let lbl_vec8 = self.asm.new_label();
                    let lbl_vec4 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, 8);
                    self.asm.jcc(Cond::B, lbl_vec4);

                    self.asm.mark_align32(lbl_vec8);
                    self.asm.bind(lbl_vec8);
                    self.asm
                        .vmulpd_yym(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    self.asm
                        .vmulpd_yym(Xmm::Xmm2, Xmm::Xmm0, Mem::base_disp(Gp::Rdx, 32));
                    if !is_sub {
                        self.asm
                            .vaddpd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                        self.asm
                            .vaddpd_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rax, 32));
                    } else {
                        self.asm.vmovupd_ym(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_yyy(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                        self.asm
                            .vmovupd_ym(SCRATCH_FP1, Mem::base_disp(Gp::Rax, 32));
                        self.asm.vsubpd_yyy(Xmm::Xmm2, SCRATCH_FP1, Xmm::Xmm2);
                    }
                    self.asm.vmovupd_my(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.vmovupd_my(Mem::base_disp(Gp::Rax, 32), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, 8);
                    self.asm.cmp_ri(true, Gp::Rcx, 8);
                    self.asm.jcc(Cond::Ae, lbl_vec8);

                    self.asm.bind(lbl_vec4);
                    self.asm.cmp_ri(true, Gp::Rcx, 4);
                    self.asm.jcc(Cond::B, lbl_tail);
                    self.asm
                        .vmulpd_yym(Xmm::Xmm1, Xmm::Xmm0, Mem::base(Gp::Rdx));
                    if !is_sub {
                        self.asm
                            .vaddpd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rax));
                    } else {
                        self.asm.vmovupd_ym(SCRATCH_FP1, Mem::base(Gp::Rax));
                        self.asm.vsubpd_yyy(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.vmovupd_my(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, 4);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                    self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                    self.asm.jcc(Cond::E, lbl_done);
                    let lbl_sc = self.asm.new_label();
                    self.asm.bind(lbl_sc);
                    self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.vmulsd_xxx(Xmm::Xmm1, Xmm::Xmm1, SCRATCH_FP2);
                    self.asm.movsd_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.vaddsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.vsubsd_xxx(Xmm::Xmm1, SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movsd_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 8);
                    self.asm.add_ri(true, Gp::Rax, 8);
                    self.asm.sub_ri(true, Gp::Rcx, 1);
                    self.asm.jcc(Cond::Ne, lbl_sc);
                } else {
                    // Pure SSE2 (`x64-v2`, zero VEX): 2× `f64` per iter + scalar tail.
                    self.asm.movaps_rr(Xmm::Xmm0, SCRATCH_FP2);
                    self.asm.unpcklpd(Xmm::Xmm0, Xmm::Xmm0);
                    let lbl_vec2 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();
                    self.asm.cmp_ri(true, Gp::Rcx, 2);
                    self.asm.jcc(Cond::B, lbl_tail);

                    self.asm.mark_align16(lbl_vec2);
                    self.asm.bind(lbl_vec2);
                    self.asm.movdqu_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.mulpd(Xmm::Xmm1, Xmm::Xmm0);
                    self.asm.movdqu_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.addpd(SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.subpd(SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movdqu_mx(Mem::base(Gp::Rax), SCRATCH_FP1);
                    self.asm.add_ri(true, Gp::Rdx, 16);
                    self.asm.add_ri(true, Gp::Rax, 16);
                    self.asm.sub_ri(true, Gp::Rcx, 2);
                    self.asm.cmp_ri(true, Gp::Rcx, 2);
                    self.asm.jcc(Cond::Ae, lbl_vec2);

                    self.asm.bind(lbl_tail);
                    self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                    self.asm.jcc(Cond::E, lbl_done);
                    self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    self.asm.mulsd(Xmm::Xmm1, SCRATCH_FP2);
                    self.asm.movsd_xm(SCRATCH_FP1, Mem::base(Gp::Rax));
                    if !is_sub {
                        self.asm.addsd(SCRATCH_FP1, Xmm::Xmm1);
                    } else {
                        self.asm.subsd(SCRATCH_FP1, Xmm::Xmm1);
                    }
                    self.asm.movsd_mx(Mem::base(Gp::Rax), SCRATCH_FP1);
                }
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
                // Load scalar RHS into Xmm0 FIRST (if scalar), then load pointer/count operands into
                // Rax=dst, Rdx=src_a, Rsi=src_b (if array), Rcx=count via alias-safe parallel moves.
                let is8 = kind.elem_bytes() == 8;
                if rhs_is_scalar {
                    if kind.elem_ty().is_fp() {
                        let rr = self.fp_read(src_b, Xmm::Xmm0);
                        if rr != Xmm::Xmm0 {
                            self.asm.movaps_rr(Xmm::Xmm0, rr);
                        }
                    } else {
                        let gr = self.gp_read(src_b, SCRATCH_GP1);
                        if is8 {
                            self.asm.movq_xr(Xmm::Xmm0, gr);
                        } else {
                            self.asm.movd_xr(Xmm::Xmm0, gr);
                        }
                    }
                    let moves = [
                        (MoveLoc::Gp(Gp::Rax), MoveLoc::from(self.loc(dst)), Ty::I32),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                } else {
                    let moves = [
                        (MoveLoc::Gp(Gp::Rax), MoveLoc::from(self.loc(dst)), Ty::I32),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rsi),
                            MoveLoc::from(self.loc(src_b)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                let lbl_done = self.asm.new_label();
                self.asm.mov_rr(false, Gp::Rcx, Gp::Rcx);
                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);
                self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                self.asm.add_rr(true, Gp::Rax, Gp::R14);
                self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                self.asm.add_rr(true, Gp::Rdx, Gp::R14);
                if !rhs_is_scalar {
                    self.asm.mov_rr(false, Gp::Rsi, Gp::Rsi);
                    self.asm.add_rr(true, Gp::Rsi, Gp::R14);
                }

                let emit_zmm_load = |asm: &mut Asm, d: Xmm, mem: Mem| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_zm(d, mem),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_zm(d, mem),
                    VecElemKind::I64Add
                    | VecElemKind::I64Sub
                    | VecElemKind::I64And
                    | VecElemKind::I64Or
                    | VecElemKind::I64Xor => asm.vmovdqu64_zm(d, mem),
                    _ => asm.vmovdqu32_zm(d, mem),
                };
                let emit_zmm_store = |asm: &mut Asm, mem: Mem, s: Xmm| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_mz(mem, s),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_mz(mem, s),
                    VecElemKind::I64Add
                    | VecElemKind::I64Sub
                    | VecElemKind::I64And
                    | VecElemKind::I64Or
                    | VecElemKind::I64Xor => asm.vmovdqu64_mz(mem, s),
                    _ => asm.vmovdqu32_mz(mem, s),
                };
                let emit_zmm_op_rr = |asm: &mut Asm, d: Xmm, a: Xmm, b: Xmm| match kind {
                    VecElemKind::I32Add => asm.vpaddd_zzz(d, a, b),
                    VecElemKind::I32Sub => asm.vpsubd_zzz(d, a, b),
                    VecElemKind::I32Mul => asm.vpmulld_zzz(d, a, b),
                    VecElemKind::I32And => asm.vpandd_zzz(d, a, b),
                    VecElemKind::I32Or => asm.vpord_zzz(d, a, b),
                    VecElemKind::I32Xor => asm.vpxord_zzz(d, a, b),
                    VecElemKind::I64Add => asm.vpaddq_zzz(d, a, b),
                    VecElemKind::I64Sub => asm.vpsubq_zzz(d, a, b),
                    VecElemKind::I64And => asm.vpandq_zzz(d, a, b),
                    VecElemKind::I64Or => asm.vporq_zzz(d, a, b),
                    VecElemKind::I64Xor => asm.vpxorq_zzz(d, a, b),
                    VecElemKind::F32Add => asm.vaddps_zzz(d, a, b),
                    VecElemKind::F32Sub => asm.vsubps_zzz(d, a, b),
                    VecElemKind::F32Mul => asm.vmulps_zzz(d, a, b),
                    VecElemKind::F32Div => asm.vdivps_zzz(d, a, b),
                    VecElemKind::F64Add => asm.vaddpd_zzz(d, a, b),
                    VecElemKind::F64Sub => asm.vsubpd_zzz(d, a, b),
                    VecElemKind::F64Mul => asm.vmulpd_zzz(d, a, b),
                    VecElemKind::F64Div => asm.vdivpd_zzz(d, a, b),
                };
                let emit_zmm_op_rm = |asm: &mut Asm, d: Xmm, a: Xmm, mem: Mem| match kind {
                    VecElemKind::I32Add => asm.vpaddd_zzm(d, a, mem),
                    VecElemKind::I32Sub => asm.vpsubd_zzm(d, a, mem),
                    VecElemKind::I32Mul => asm.vpmulld_zzm(d, a, mem),
                    VecElemKind::I32And => asm.vpandd_zzm(d, a, mem),
                    VecElemKind::I32Or => asm.vpord_zzm(d, a, mem),
                    VecElemKind::I32Xor => asm.vpxord_zzm(d, a, mem),
                    VecElemKind::I64Add => asm.vpaddq_zzm(d, a, mem),
                    VecElemKind::I64Sub => asm.vpsubq_zzm(d, a, mem),
                    VecElemKind::I64And => asm.vpandq_zzm(d, a, mem),
                    VecElemKind::I64Or => asm.vporq_zzm(d, a, mem),
                    VecElemKind::I64Xor => asm.vpxorq_zzm(d, a, mem),
                    VecElemKind::F32Add => asm.vaddps_zzm(d, a, mem),
                    VecElemKind::F32Sub => asm.vsubps_zzm(d, a, mem),
                    VecElemKind::F32Mul => asm.vmulps_zzm(d, a, mem),
                    VecElemKind::F32Div => asm.vdivps_zzm(d, a, mem),
                    VecElemKind::F64Add => asm.vaddpd_zzm(d, a, mem),
                    VecElemKind::F64Sub => asm.vsubpd_zzm(d, a, mem),
                    VecElemKind::F64Mul => asm.vmulpd_zzm(d, a, mem),
                    VecElemKind::F64Div => asm.vdivpd_zzm(d, a, mem),
                };
                let emit_ymm_load = |asm: &mut Asm, d: Xmm, mem: Mem| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_ym(d, mem),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_ym(d, mem),
                    _ => asm.vmovdqu_ym(d, mem),
                };
                let emit_ymm_store = |asm: &mut Asm, mem: Mem, s: Xmm| match kind {
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => asm.vmovups_my(mem, s),
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => asm.vmovupd_my(mem, s),
                    _ => asm.vmovdqu_my(mem, s),
                };
                let emit_ymm_op_rr = |asm: &mut Asm, d: Xmm, a: Xmm, b: Xmm| match kind {
                    VecElemKind::I32Add => asm.vpaddd_yyy(d, a, b),
                    VecElemKind::I32Sub => asm.vpsubd_yyy(d, a, b),
                    VecElemKind::I32Mul => asm.vpmulld_yyy(d, a, b),
                    VecElemKind::I32And | VecElemKind::I64And => asm.vpand_yyy(d, a, b),
                    VecElemKind::I32Or | VecElemKind::I64Or => asm.vpor_yyy(d, a, b),
                    VecElemKind::I32Xor | VecElemKind::I64Xor => asm.vpxor_yyy(d, a, b),
                    VecElemKind::I64Add => asm.vpaddq_yyy(d, a, b),
                    VecElemKind::I64Sub => asm.vpsubq_yyy(d, a, b),
                    VecElemKind::F32Add => asm.vaddps_yyy(d, a, b),
                    VecElemKind::F32Sub => asm.vsubps_yyy(d, a, b),
                    VecElemKind::F32Mul => asm.vmulps_yyy(d, a, b),
                    VecElemKind::F32Div => asm.vdivps_yyy(d, a, b),
                    VecElemKind::F64Add => asm.vaddpd_yyy(d, a, b),
                    VecElemKind::F64Sub => asm.vsubpd_yyy(d, a, b),
                    VecElemKind::F64Mul => asm.vmulpd_yyy(d, a, b),
                    VecElemKind::F64Div => asm.vdivpd_yyy(d, a, b),
                };
                let emit_ymm_op_rm = |asm: &mut Asm, d: Xmm, a: Xmm, mem: Mem| match kind {
                    VecElemKind::I32Add => asm.vpaddd_yym(d, a, mem),
                    VecElemKind::I32Sub => asm.vpsubd_yym(d, a, mem),
                    VecElemKind::I32Mul => asm.vpmulld_yym(d, a, mem),
                    VecElemKind::I32And | VecElemKind::I64And => asm.vpand_yym(d, a, mem),
                    VecElemKind::I32Or | VecElemKind::I64Or => asm.vpor_yym(d, a, mem),
                    VecElemKind::I32Xor | VecElemKind::I64Xor => asm.vpxor_yym(d, a, mem),
                    VecElemKind::I64Add => asm.vpaddq_yym(d, a, mem),
                    VecElemKind::I64Sub => asm.vpsubq_yym(d, a, mem),
                    VecElemKind::F32Add => asm.vaddps_yym(d, a, mem),
                    VecElemKind::F32Sub => asm.vsubps_yym(d, a, mem),
                    VecElemKind::F32Mul => asm.vmulps_yym(d, a, mem),
                    VecElemKind::F32Div => asm.vdivps_yym(d, a, mem),
                    VecElemKind::F64Add => asm.vaddpd_yym(d, a, mem),
                    VecElemKind::F64Sub => asm.vsubpd_yym(d, a, mem),
                    VecElemKind::F64Mul => asm.vmulpd_yym(d, a, mem),
                    VecElemKind::F64Div => asm.vdivpd_yym(d, a, mem),
                };
                let emit_xmm_op_rr = |asm: &mut Asm, d: Xmm, b: Xmm| match kind {
                    VecElemKind::I32Add => asm.paddd(d, b),
                    VecElemKind::I32Sub => asm.psubd(d, b),
                    VecElemKind::I32Mul => asm.pmulld(d, b),
                    VecElemKind::I32And | VecElemKind::I64And => asm.pand(d, b),
                    VecElemKind::I32Or | VecElemKind::I64Or => asm.por(d, b),
                    VecElemKind::I32Xor | VecElemKind::I64Xor => asm.pxor(d, b),
                    VecElemKind::I64Add => asm.paddq(d, b),
                    VecElemKind::I64Sub => asm.psubq(d, b),
                    VecElemKind::F32Add => asm.addps(d, b),
                    VecElemKind::F32Sub => asm.subps(d, b),
                    VecElemKind::F32Mul => asm.mulps(d, b),
                    VecElemKind::F32Div => asm.divps(d, b),
                    VecElemKind::F64Add => asm.addpd(d, b),
                    VecElemKind::F64Sub => asm.subpd(d, b),
                    VecElemKind::F64Mul => asm.mulpd(d, b),
                    VecElemKind::F64Div => asm.divpd(d, b),
                };

                let lanes_zmm: i32 = if is8 { 8 } else { 16 };
                let lanes_ymm: i32 = if is8 { 4 } else { 8 };
                let lanes_xmm: i32 = if is8 { 2 } else { 4 };

                if self.isa.has_avx512 {
                    if rhs_is_scalar {
                        match kind.elem_ty() {
                            Ty::I32 => self.asm.vpbroadcastd_zx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::I64 => self.asm.vpbroadcastq_zx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F32 => self.asm.vbroadcastss_zx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F64 => self.asm.vbroadcastsd_zx(Xmm::Xmm0, Xmm::Xmm0),
                            _ => unreachable!(),
                        }
                    }
                    let lbl_z2 = self.asm.new_label();
                    let lbl_z1 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::B, lbl_z1);
                    self.asm.mark_align32(lbl_z2);
                    self.asm.bind(lbl_z2);
                    emit_zmm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    emit_zmm_load(&mut self.asm, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 64));
                    if rhs_is_scalar {
                        emit_zmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                        emit_zmm_op_rr(&mut self.asm, Xmm::Xmm2, Xmm::Xmm2, Xmm::Xmm0);
                    } else {
                        emit_zmm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        emit_zmm_op_rm(
                            &mut self.asm,
                            Xmm::Xmm2,
                            Xmm::Xmm2,
                            Mem::base_disp(Gp::Rsi, 64),
                        );
                        self.asm.add_ri(true, Gp::Rsi, 128);
                    }
                    emit_zmm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    emit_zmm_store(&mut self.asm, Mem::base_disp(Gp::Rax, 64), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 128);
                    self.asm.add_ri(true, Gp::Rax, 128);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::Ae, lbl_z2);

                    self.asm.bind(lbl_z1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm);
                    self.asm.jcc(Cond::B, lbl_y1);
                    emit_zmm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_zmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        emit_zmm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        self.asm.add_ri(true, Gp::Rsi, 64);
                    }
                    emit_zmm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm);

                    self.asm.bind(lbl_y1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_tail);
                    emit_ymm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        emit_ymm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        self.asm.add_ri(true, Gp::Rsi, 32);
                    }
                    emit_ymm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                } else if self.isa.has_avx2 {
                    if rhs_is_scalar {
                        match kind.elem_ty() {
                            Ty::I32 => self.asm.vpbroadcastd_yx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::I64 => self.asm.vpbroadcastq_yx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F32 => self.asm.vbroadcastss_yx(Xmm::Xmm0, Xmm::Xmm0),
                            Ty::F64 => self.asm.vbroadcastsd_yx(Xmm::Xmm0, Xmm::Xmm0),
                            _ => unreachable!(),
                        }
                    }
                    let lbl_y2 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::B, lbl_y1);
                    self.asm.mark_align32(lbl_y2);
                    self.asm.bind(lbl_y2);
                    emit_ymm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    emit_ymm_load(&mut self.asm, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 32));
                    if rhs_is_scalar {
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm2, Xmm::Xmm2, Xmm::Xmm0);
                    } else {
                        emit_ymm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        emit_ymm_op_rm(
                            &mut self.asm,
                            Xmm::Xmm2,
                            Xmm::Xmm2,
                            Mem::base_disp(Gp::Rsi, 32),
                        );
                        self.asm.add_ri(true, Gp::Rsi, 64);
                    }
                    emit_ymm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    emit_ymm_store(&mut self.asm, Mem::base_disp(Gp::Rax, 32), Xmm::Xmm2);
                    self.asm.add_ri(true, Gp::Rdx, 64);
                    self.asm.add_ri(true, Gp::Rax, 64);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::Ae, lbl_y2);

                    self.asm.bind(lbl_y1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_tail);
                    emit_ymm_load(&mut self.asm, Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_ymm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        emit_ymm_op_rm(&mut self.asm, Xmm::Xmm1, Xmm::Xmm1, Mem::base(Gp::Rsi));
                        self.asm.add_ri(true, Gp::Rsi, 32);
                    }
                    emit_ymm_store(&mut self.asm, Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 32);
                    self.asm.add_ri(true, Gp::Rax, 32);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_tail);
                    self.asm.vzeroupper();
                } else {
                    if rhs_is_scalar {
                        if is8 {
                            self.asm.punpcklqdq(Xmm::Xmm0, Xmm::Xmm0);
                        } else {
                            self.asm.pshufd(Xmm::Xmm0, Xmm::Xmm0, 0x00);
                        }
                    }
                    let lbl_x1 = self.asm.new_label();
                    let lbl_tail = self.asm.new_label();
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::B, lbl_tail);
                    self.asm.mark_align16(lbl_x1);
                    self.asm.bind(lbl_x1);
                    self.asm.movdqu_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                    if rhs_is_scalar {
                        emit_xmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm0);
                    } else {
                        self.asm.movdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rsi));
                        emit_xmm_op_rr(&mut self.asm, Xmm::Xmm1, Xmm::Xmm2);
                        self.asm.add_ri(true, Gp::Rsi, 16);
                    }
                    self.asm.movdqu_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    self.asm.add_ri(true, Gp::Rdx, 16);
                    self.asm.add_ri(true, Gp::Rax, 16);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::Ae, lbl_x1);
                    self.asm.bind(lbl_tail);
                }

                // Exact scalar tail for remaining `Rcx` elements (`0..lanes-1`).
                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);
                if rhs_is_scalar && !kind.elem_ty().is_fp() {
                    if is8 {
                        self.asm.movq_rx(SCRATCH_GP2, Xmm::Xmm0);
                    } else {
                        self.asm.movd_rx(SCRATCH_GP2, Xmm::Xmm0);
                    }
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
                        self.asm.mov_rm(is8, SCRATCH_GP1, Mem::base(Gp::Rdx));
                        let rhs_r = if rhs_is_scalar {
                            SCRATCH_GP2
                        } else {
                            self.asm.mov_rm(is8, SCRATCH_GP2, Mem::base(Gp::Rsi));
                            self.asm.add_ri(true, Gp::Rsi, if is8 { 8 } else { 4 });
                            SCRATCH_GP2
                        };
                        match kind {
                            VecElemKind::I32Add | VecElemKind::I64Add => {
                                self.asm.add_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Sub | VecElemKind::I64Sub => {
                                self.asm.sub_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Mul => self.asm.imul_rr(false, SCRATCH_GP1, rhs_r),
                            VecElemKind::I32And | VecElemKind::I64And => {
                                self.asm.and_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Or | VecElemKind::I64Or => {
                                self.asm.or_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            VecElemKind::I32Xor | VecElemKind::I64Xor => {
                                self.asm.xor_rr(is8, SCRATCH_GP1, rhs_r)
                            }
                            _ => unreachable!(),
                        }
                        self.asm.mov_mr(is8, Mem::base(Gp::Rax), SCRATCH_GP1);
                    }
                    VecElemKind::F32Add
                    | VecElemKind::F32Sub
                    | VecElemKind::F32Mul
                    | VecElemKind::F32Div => {
                        self.asm.movss_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                        let rhs_x = if rhs_is_scalar {
                            Xmm::Xmm0
                        } else {
                            self.asm.movss_xm(Xmm::Xmm2, Mem::base(Gp::Rsi));
                            self.asm.add_ri(true, Gp::Rsi, 4);
                            Xmm::Xmm2
                        };
                        match kind {
                            VecElemKind::F32Add => self.asm.addss(Xmm::Xmm1, rhs_x),
                            VecElemKind::F32Sub => self.asm.subss(Xmm::Xmm1, rhs_x),
                            VecElemKind::F32Mul => self.asm.mulss(Xmm::Xmm1, rhs_x),
                            VecElemKind::F32Div => self.asm.divss(Xmm::Xmm1, rhs_x),
                            _ => unreachable!(),
                        }
                        self.asm.movss_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    }
                    VecElemKind::F64Add
                    | VecElemKind::F64Sub
                    | VecElemKind::F64Mul
                    | VecElemKind::F64Div => {
                        self.asm.movsd_xm(Xmm::Xmm1, Mem::base(Gp::Rdx));
                        let rhs_x = if rhs_is_scalar {
                            Xmm::Xmm0
                        } else {
                            self.asm.movsd_xm(Xmm::Xmm2, Mem::base(Gp::Rsi));
                            self.asm.add_ri(true, Gp::Rsi, 8);
                            Xmm::Xmm2
                        };
                        match kind {
                            VecElemKind::F64Add => self.asm.addsd(Xmm::Xmm1, rhs_x),
                            VecElemKind::F64Sub => self.asm.subsd(Xmm::Xmm1, rhs_x),
                            VecElemKind::F64Mul => self.asm.mulsd(Xmm::Xmm1, rhs_x),
                            VecElemKind::F64Div => self.asm.divsd(Xmm::Xmm1, rhs_x),
                            _ => unreachable!(),
                        }
                        self.asm.movsd_mx(Mem::base(Gp::Rax), Xmm::Xmm1);
                    }
                }
                self.asm.add_ri(true, Gp::Rdx, if is8 { 8 } else { 4 });
                self.asm.add_ri(true, Gp::Rax, if is8 { 8 } else { 4 });
                self.asm.sub_ri(true, Gp::Rcx, 1);
                self.asm.jcc(Cond::Ne, lbl_sc);
                self.asm.bind(lbl_done);
            }
            Op::VecReduceLoop {
                kind,
                src_a,
                src_b,
                count,
            } => {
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
                if is_dot || is_widen_xor {
                    let moves = [
                        (
                            MoveLoc::Gp(Gp::Rax),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rdx),
                            MoveLoc::from(self.loc(src_b)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                } else {
                    let moves = [
                        (
                            MoveLoc::Gp(Gp::Rax),
                            MoveLoc::from(self.loc(src_a)),
                            Ty::I32,
                        ),
                        (
                            MoveLoc::Gp(Gp::Rcx),
                            MoveLoc::from(self.loc(count)),
                            Ty::I32,
                        ),
                    ];
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                let lbl_zero = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.mov_rr(false, Gp::Rcx, Gp::Rcx);
                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_zero);
                self.asm.mov_rr(false, Gp::Rax, Gp::Rax);
                self.asm.add_rr(true, Gp::Rax, Gp::R14);
                if is_dot {
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                    self.asm.add_rr(true, Gp::Rdx, Gp::R14);
                } else if is_widen_xor {
                    self.asm.mov_rr(false, Gp::Rdx, Gp::Rdx);
                    // Load u32 XOR mask into `SCRATCH_FP2` BEFORE any VEX/EVEX ops to avoid transition stall.
                    self.asm.movd_xr(SCRATCH_FP2, Gp::Rdx);
                }

                let lanes_zmm: i32 = if res_is64 { 8 } else { 16 };
                let lanes_ymm: i32 = if res_is64 { 4 } else { 8 };
                let lanes_xmm: i32 = if elem_is8 { 2 } else { 4 };
                let elem_b: i32 = if elem_is8 { 8 } else { 4 };
                let bytes_zmm: i32 = lanes_zmm * elem_b;
                let bytes_ymm: i32 = lanes_ymm * elem_b;

                if self.isa.has_avx512 {
                    self.asm.vpxord_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxord_zzz(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm1);
                    if is_widen_xor {
                        self.asm.vpbroadcastd_yx(SCRATCH_FP2, SCRATCH_FP2);
                    }
                    let lbl_z2 = self.asm.new_label();
                    let lbl_z1 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_red = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::B, lbl_z1);
                    self.asm.mark_align32(lbl_z2);
                    self.asm.bind(lbl_z2);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I32Xor => {
                            self.asm
                                .vpxord_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpxord_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddq_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I64Xor => {
                            self.asm
                                .vpxorq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpxorq_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu32_zm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm
                                .vmovdqu32_zm(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 64));
                            self.asm
                                .vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 64));
                            self.asm.vpaddd_zzz(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 128);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_zy(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 32));
                            if is_widen_xor {
                                self.asm.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_zy(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_zzz(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_zmm * 2);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm * 2);
                    self.asm.jcc(Cond::Ae, lbl_z2);

                    self.asm.bind(lbl_z1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_zmm);
                    self.asm.jcc(Cond::B, lbl_y1);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Xor => {
                            self.asm
                                .vpxord_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Xor => {
                            self.asm
                                .vpxorq_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu32_zm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 64);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_zy(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_zmm);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_zmm);

                    self.asm.bind(lbl_y1);
                    // Merge ZMM1 into ZMM0, then fold upper 256 bits -> YMM0.
                    match kind {
                        VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                            self.asm.vpaddd_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I32Xor => {
                            self.asm.vpxord_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Sum
                        | VecReduceKind::U32ZextSum
                        | VecReduceKind::U32XorZextSum => {
                            self.asm.vpaddq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Xor => {
                            self.asm.vpxorq_zzz(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                    }
                    self.asm.vextracti64x4_yz(Xmm::Xmm1, Xmm::Xmm0, 1);
                    match kind {
                        VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Sum
                        | VecReduceKind::U32ZextSum
                        | VecReduceKind::U32XorZextSum => {
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                    }
                    // Optional YMM chunk.
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_red);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 32);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_ymm);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_red);
                    self.asm.vextracti128_xy(Xmm::Xmm1, Xmm::Xmm0, 1);
                    self.asm.vzeroupper();
                    if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else if res_is64 {
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                } else if self.isa.has_avx2 {
                    self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm0);
                    self.asm.vpxor_yyy(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm1);
                    if is_widen_xor {
                        self.asm.vpbroadcastd_xx(SCRATCH_FP2, SCRATCH_FP2);
                    }
                    let lbl_y2 = self.asm.new_label();
                    let lbl_y1 = self.asm.new_label();
                    let lbl_red = self.asm.new_label();

                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::B, lbl_y1);
                    self.asm.mark_align32(lbl_y2);
                    self.asm.bind(lbl_y2);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddd_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 32));
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpxor_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 32));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                            self.asm
                                .vpaddq_yym(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 32));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 32));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 32));
                            self.asm.vpaddd_yyy(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 64);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base_disp(Gp::Rax, 16));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm1, Xmm::Xmm1, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_ymm * 2);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm * 2);
                    self.asm.jcc(Cond::Ae, lbl_y2);

                    self.asm.bind(lbl_y1);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_ymm);
                    self.asm.jcc(Cond::B, lbl_red);
                    match kind {
                        VecReduceKind::I32Sum => {
                            self.asm
                                .vpaddd_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I64Sum => {
                            self.asm
                                .vpaddq_yym(Xmm::Xmm0, Xmm::Xmm0, Mem::base(Gp::Rax));
                        }
                        VecReduceKind::I32Dot => {
                            self.asm.vmovdqu_ym(Xmm::Xmm2, Mem::base(Gp::Rax));
                            self.asm
                                .vpmulld_yym(Xmm::Xmm2, Xmm::Xmm2, Mem::base(Gp::Rdx));
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                            self.asm.add_ri(true, Gp::Rdx, 32);
                        }
                        VecReduceKind::U32ZextSum | VecReduceKind::U32XorZextSum => {
                            self.asm.vmovdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rax));
                            if is_widen_xor {
                                self.asm.vpxor_xxx(Xmm::Xmm2, Xmm::Xmm2, SCRATCH_FP2);
                            }
                            self.asm.vpmovzxdq_yx(Xmm::Xmm2, Xmm::Xmm2);
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm2);
                        }
                    }
                    self.asm.add_ri(true, Gp::Rax, bytes_ymm);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_ymm);

                    self.asm.bind(lbl_red);
                    match kind {
                        VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                            self.asm.vpaddd_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I32Xor | VecReduceKind::I64Xor => {
                            self.asm.vpxor_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                        VecReduceKind::I64Sum
                        | VecReduceKind::U32ZextSum
                        | VecReduceKind::U32XorZextSum => {
                            self.asm.vpaddq_yyy(Xmm::Xmm0, Xmm::Xmm0, Xmm::Xmm1);
                        }
                    }
                    self.asm.vextracti128_xy(Xmm::Xmm1, Xmm::Xmm0, 1);
                    self.asm.vzeroupper();
                    if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else if res_is64 {
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                } else {
                    self.asm.pxor(Xmm::Xmm0, Xmm::Xmm0);
                    if is_widen {
                        self.asm.pxor(SCRATCH_FP1, SCRATCH_FP1);
                        if is_widen_xor {
                            self.asm.pshufd(SCRATCH_FP2, SCRATCH_FP2, 0);
                        }
                    }
                    let lbl_x1 = self.asm.new_label();
                    let lbl_red = self.asm.new_label();
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::B, lbl_red);
                    self.asm.mark_align16(lbl_x1);
                    self.asm.bind(lbl_x1);
                    self.asm.movdqu_xm(Xmm::Xmm1, Mem::base(Gp::Rax));
                    if is_dot {
                        self.asm.movdqu_xm(Xmm::Xmm2, Mem::base(Gp::Rdx));
                        self.asm.pmulld(Xmm::Xmm1, Xmm::Xmm2);
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                        self.asm.add_ri(true, Gp::Rdx, 16);
                    } else if is_widen {
                        if is_widen_xor {
                            self.asm.pxor(Xmm::Xmm1, SCRATCH_FP2);
                        }
                        self.asm.movaps_rr(Xmm::Xmm2, Xmm::Xmm1);
                        self.asm.punpckldq(Xmm::Xmm1, SCRATCH_FP1);
                        self.asm.punpckhdq(Xmm::Xmm2, SCRATCH_FP1);
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm2);
                    } else if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else if elem_is8 {
                        self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                    self.asm.add_ri(true, Gp::Rax, 16);
                    self.asm.sub_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.cmp_ri(true, Gp::Rcx, lanes_xmm);
                    self.asm.jcc(Cond::Ae, lbl_x1);
                    self.asm.bind(lbl_red);
                }

                // Horizontally reduce 128-bit `Xmm0` -> `SCRATCH_GP1`, then fold remaining scalar tail.
                self.asm.pshufd(Xmm::Xmm1, Xmm::Xmm0, 0xee);
                if is_xor {
                    self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                } else if res_is64 {
                    self.asm.paddq(Xmm::Xmm0, Xmm::Xmm1);
                } else {
                    self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                }
                if !res_is64 {
                    self.asm.pshufd(Xmm::Xmm1, Xmm::Xmm0, 0x55);
                    if is_xor {
                        self.asm.pxor(Xmm::Xmm0, Xmm::Xmm1);
                    } else {
                        self.asm.paddd(Xmm::Xmm0, Xmm::Xmm1);
                    }
                    self.asm.movd_rx(SCRATCH_GP1, Xmm::Xmm0);
                } else {
                    self.asm.movq_rx(SCRATCH_GP1, Xmm::Xmm0);
                }

                self.asm.test_rr(true, Gp::Rcx, Gp::Rcx);
                self.asm.jcc(Cond::E, lbl_done);
                let lbl_sc = self.asm.new_label();
                self.asm.bind(lbl_sc);
                self.asm.mov_rm(elem_is8, SCRATCH_GP2, Mem::base(Gp::Rax));
                if is_dot {
                    self.asm.imul_rm(false, SCRATCH_GP2, Mem::base(Gp::Rdx));
                    self.asm.add_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                    self.asm.add_ri(true, Gp::Rdx, 4);
                } else if is_widen {
                    if is_widen_xor {
                        self.asm.xor_rr(false, SCRATCH_GP2, Gp::Rdx);
                    }
                    self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                } else if is_xor {
                    self.asm.xor_rr(elem_is8, SCRATCH_GP1, SCRATCH_GP2);
                } else {
                    self.asm.add_rr(elem_is8, SCRATCH_GP1, SCRATCH_GP2);
                }
                self.asm.add_ri(true, Gp::Rax, elem_b);
                self.asm.sub_ri(true, Gp::Rcx, 1);
                self.asm.jcc(Cond::Ne, lbl_sc);
                self.asm.jmp(lbl_done);

                self.asm.bind(lbl_zero);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.bind(lbl_done);
                self.gp_commit(r, SCRATCH_GP1);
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
                // Compute effective memory operands cleanly using `SCRATCH_GP1` (lhs/dst) and `SCRATCH_GP2` (rhs).
                let load_addr_reg = |this: &mut Self, addr_v: Val, dst_reg: Gp| {
                    let ar = this.gp_read(addr_v, dst_reg);
                    if ar != dst_reg {
                        this.asm.mov_rr(this.ir.memory64, dst_reg, ar);
                    } else if !this.ir.memory64 {
                        this.asm.mov_rr(false, dst_reg, dst_reg);
                    }
                };
                let mem_pair = |off: u64, reg: Gp| -> Result<(Mem, Mem), String> {
                    let d0 = i32::try_from(off).map_err(|_| "x64: F64x4BinMem offset > i32")?;
                    let d1 = off
                        .checked_add(16)
                        .and_then(|v| i32::try_from(v).ok())
                        .ok_or_else(|| "x64: F64x4BinMem offset+16 > i32".to_string())?;
                    Ok((
                        Mem::indexed(Gp::R14, reg, 1, d0),
                        Mem::indexed(Gp::R14, reg, 1, d1),
                    ))
                };

                if self.isa.has_avx2 {
                    load_addr_reg(self, lhs, SCRATCH_GP1);
                    let (lhs_m0, _) = mem_pair(lhs_off, SCRATCH_GP1)?;
                    self.asm.vmovupd_ym(SCRATCH_FP1, lhs_m0);
                    if rhs_is_splat {
                        let rr = self.fp_read_low16(rhs, SCRATCH_FP2);
                        self.asm.vbroadcastsd_yx(SCRATCH_FP2, rr);
                        match op {
                            FloatBinOp::Add => {
                                self.asm.vaddpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            FloatBinOp::Sub => {
                                self.asm.vsubpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            FloatBinOp::Mul => {
                                self.asm.vmulpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            FloatBinOp::Div => {
                                self.asm.vdivpd_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2)
                            }
                            _ => unreachable!(),
                        }
                    } else {
                        load_addr_reg(self, rhs, SCRATCH_GP2);
                        let (rhs_m0, _) = mem_pair(rhs_off, SCRATCH_GP2)?;
                        match op {
                            FloatBinOp::Add => {
                                self.asm.vaddpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            FloatBinOp::Sub => {
                                self.asm.vsubpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            FloatBinOp::Mul => {
                                self.asm.vmulpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            FloatBinOp::Div => {
                                self.asm.vdivpd_yym(SCRATCH_FP1, SCRATCH_FP1, rhs_m0)
                            }
                            _ => unreachable!(),
                        }
                    }
                    load_addr_reg(self, dst, SCRATCH_GP1);
                    let (dst_m0, _) = mem_pair(dst_off, SCRATCH_GP1)?;
                    self.asm.vmovupd_my(dst_m0, SCRATCH_FP1);
                } else {
                    // Portable 2×128-bit SSE2 fallback (exact same load-all-before-store order).
                    // If `rhs_is_splat`, read `rhs` into `SCRATCH_FP2` BEFORE clobbering `Xmm0`
                    // (in case `rhs` itself is allocated to `Xmm0`!).
                    if rhs_is_splat {
                        let rr = self.fp_read(rhs, SCRATCH_FP2);
                        self.asm.movaps_rr(SCRATCH_FP2, rr);
                        self.asm.unpcklpd(SCRATCH_FP2, SCRATCH_FP2);
                    }
                    load_addr_reg(self, lhs, SCRATCH_GP1);
                    let (lhs_m0, lhs_m1) = mem_pair(lhs_off, SCRATCH_GP1)?;
                    self.asm.movdqu_xm(SCRATCH_FP1, lhs_m0);
                    // Preserve `Xmm0` in `ctx->scratch_v128` to hold hi half while computing lo half.
                    self.asm.movdqu_mx(
                        Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                        Xmm::Xmm0,
                    );
                    self.asm.movdqu_xm(Xmm::Xmm0, lhs_m1);
                    if rhs_is_splat {
                        match op {
                            FloatBinOp::Add => {
                                self.asm.addpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.addpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            FloatBinOp::Sub => {
                                self.asm.subpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.subpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            FloatBinOp::Mul => {
                                self.asm.mulpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.mulpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            FloatBinOp::Div => {
                                self.asm.divpd(SCRATCH_FP1, SCRATCH_FP2);
                                self.asm.divpd(Xmm::Xmm0, SCRATCH_FP2);
                            }
                            _ => unreachable!(),
                        }
                    } else {
                        load_addr_reg(self, rhs, SCRATCH_GP2);
                        let (rhs_m0, rhs_m1) = mem_pair(rhs_off, SCRATCH_GP2)?;
                        self.asm.movdqu_xm(SCRATCH_FP2, rhs_m0);
                        match op {
                            FloatBinOp::Add => self.asm.addpd(SCRATCH_FP1, SCRATCH_FP2),
                            FloatBinOp::Sub => self.asm.subpd(SCRATCH_FP1, SCRATCH_FP2),
                            FloatBinOp::Mul => self.asm.mulpd(SCRATCH_FP1, SCRATCH_FP2),
                            FloatBinOp::Div => self.asm.divpd(SCRATCH_FP1, SCRATCH_FP2),
                            _ => unreachable!(),
                        }
                        self.asm.movdqu_xm(SCRATCH_FP2, rhs_m1);
                        match op {
                            FloatBinOp::Add => self.asm.addpd(Xmm::Xmm0, SCRATCH_FP2),
                            FloatBinOp::Sub => self.asm.subpd(Xmm::Xmm0, SCRATCH_FP2),
                            FloatBinOp::Mul => self.asm.mulpd(Xmm::Xmm0, SCRATCH_FP2),
                            FloatBinOp::Div => self.asm.divpd(Xmm::Xmm0, SCRATCH_FP2),
                            _ => unreachable!(),
                        }
                    }
                    load_addr_reg(self, dst, SCRATCH_GP1);
                    let (dst_m0, dst_m1) = mem_pair(dst_off, SCRATCH_GP1)?;
                    self.asm.movdqu_mx(dst_m0, SCRATCH_FP1);
                    self.asm.movdqu_mx(dst_m1, Xmm::Xmm0);
                    self.asm.movdqu_xm(
                        Xmm::Xmm0,
                        Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                    );
                }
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
                let emit_stream_mem = |this: &mut Self,
                                       mem: u32,
                                       addr: Val,
                                       off64: u64,
                                       access_bytes: u64,
                                       checked: bool|
                 -> Mem {
                    if mem == 0 {
                        let ar = this.gp_read(addr, SCRATCH_GP2);
                        let guard_ok = this.layout.use_guard_pages
                            && !this.layout.memory64
                            && off64 <= u32::MAX as u64 - access_bytes;
                        let (eff_ar, eff_off) =
                            if this.layout.spectre_mitigations || (!checked && !guard_ok) {
                                this.emit_bounds_check_for_access(ar, off64, access_bytes)
                            } else {
                                (ar, off64)
                            };
                        this.mem_addr(eff_ar, eff_off)
                    } else {
                        this.emit_extra_mem_addr(mem, addr, off64, access_bytes)
                    }
                };
                if self.isa.has_avx2 {
                    let mem_op_a =
                        emit_stream_mem(self, mem_a, addr_a, u64::from(off_a), 32, checked_a);
                    let va = self.fp_read_low16(vec_a, SCRATCH_FP1);
                    let y = if self.use_wide_mask_regs {
                        va
                    } else {
                        self.asm.vinserti128_yyx(SCRATCH_FP1, va, va, 1);
                        SCRATCH_FP1
                    };
                    self.asm.vpcmpeqb_yym(SCRATCH_FP1, y, mem_op_a);
                    if combine != ByteMaskCombine::None {
                        let mem_op_b =
                            emit_stream_mem(self, mem_b, addr_b, u64::from(off_b), 32, checked_b);
                        let vb = self.fp_read_low16(vec_b, SCRATCH_FP2);
                        let y = if self.use_wide_mask_regs {
                            vb
                        } else {
                            self.asm.vinserti128_yyx(SCRATCH_FP2, vb, vb, 1);
                            SCRATCH_FP2
                        };
                        self.asm.vpcmpeqb_yym(SCRATCH_FP2, y, mem_op_b);
                        match combine {
                            ByteMaskCombine::None => unreachable!(),
                            ByteMaskCombine::And => {
                                self.asm.vpand_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::Or => {
                                self.asm.vpor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::Xor => {
                                self.asm.vpxor_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::MinU => {
                                self.asm.vpminub_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                            ByteMaskCombine::MaxU => {
                                self.asm.vpmaxub_yyy(SCRATCH_FP1, SCRATCH_FP1, SCRATCH_FP2);
                            }
                        }
                    }
                    let d = self.gp_write_reg(r);
                    self.asm.vpmovmskb_ymm(d, SCRATCH_FP1);
                    self.gp_commit(r, d);
                } else {
                    // Exact 2×128-bit SSE2 fallback (`x64-v2`).
                    for half_off in [0u64, 16u64] {
                        let acc_bytes = if half_off == 0 { 32 } else { 16 };
                        let chk_a = if half_off == 0 {
                            checked_a
                        } else {
                            !self.layout.spectre_mitigations
                        };
                        let mem_op_a = emit_stream_mem(
                            self,
                            mem_a,
                            addr_a,
                            u64::from(off_a) + half_off,
                            acc_bytes,
                            chk_a,
                        );
                        self.asm.movdqu_xm(SCRATCH_FP1, mem_op_a);
                        let va = self.fp_read_low16(vec_a, SCRATCH_FP2);
                        self.asm.pcmpeqb(SCRATCH_FP1, va);
                        if combine != ByteMaskCombine::None {
                            self.asm.movdqu_mx(
                                Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                                SCRATCH_FP1,
                            );
                            let chk_b = if half_off == 0 {
                                checked_b
                            } else {
                                !self.layout.spectre_mitigations
                            };
                            let mem_op_b = emit_stream_mem(
                                self,
                                mem_b,
                                addr_b,
                                u64::from(off_b) + half_off,
                                acc_bytes,
                                chk_b,
                            );
                            self.asm.movdqu_xm(SCRATCH_FP1, mem_op_b);
                            let vb = self.fp_read_low16(vec_b, SCRATCH_FP2);
                            self.asm.pcmpeqb(SCRATCH_FP1, vb);
                            self.asm.movdqu_xm(
                                SCRATCH_FP2,
                                Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                            );
                            match combine {
                                ByteMaskCombine::None => unreachable!(),
                                ByteMaskCombine::And => self.asm.pand(SCRATCH_FP1, SCRATCH_FP2),
                                ByteMaskCombine::Or => self.asm.por(SCRATCH_FP1, SCRATCH_FP2),
                                ByteMaskCombine::Xor => self.asm.pxor(SCRATCH_FP1, SCRATCH_FP2),
                                ByteMaskCombine::MinU => {
                                    self.asm.pminub(SCRATCH_FP1, SCRATCH_FP2);
                                }
                                ByteMaskCombine::MaxU => {
                                    self.asm.pmaxub(SCRATCH_FP1, SCRATCH_FP2);
                                }
                            }
                        }
                        self.asm.pmovmskb(SCRATCH_GP1, SCRATCH_FP1);
                        if half_off == 0 {
                            self.asm.mov_mr(
                                false,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                                SCRATCH_GP1,
                            );
                        } else {
                            self.asm.shl_imm(false, SCRATCH_GP1, 16);
                            self.asm.or_rm(
                                false,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                            );
                            let d = self.gp_write_reg(r);
                            if d != SCRATCH_GP1 {
                                self.asm.mov_rr(false, d, SCRATCH_GP1);
                            }
                            self.gp_commit(r, d);
                        }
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
                let slot_reg = |s: u8| if s == 0 { SCRATCH_FP1 } else { SCRATCH_FP2 };
                let mem_at = |this: &mut Self, addr_v: Val, off: u32| -> Mem {
                    if let Loc::Gp(g) = this.loc(addr_v)
                        && (this.ir.memory64 || this.is_upper32_zero(addr_v))
                    {
                        return Mem::indexed(Gp::R14, g, 1, off as i32);
                    }
                    let ar = this.gp_read(addr_v, SCRATCH_GP1);
                    if ar != SCRATCH_GP1 {
                        this.asm.mov_rr(this.ir.memory64, SCRATCH_GP1, ar);
                    } else if !this.ir.memory64 {
                        this.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    }
                    Mem::indexed(Gp::R14, SCRATCH_GP1, 1, off as i32)
                };
                let load_eff_into = |this: &mut Self, addr_v: Val, off: u32, dst_gp: Gp| {
                    let ar = this.gp_read(addr_v, dst_gp);
                    if ar != dst_gp {
                        this.asm.mov_rr(this.ir.memory64, dst_gp, ar);
                    } else if !this.ir.memory64 {
                        this.asm.mov_rr(false, dst_gp, dst_gp);
                    }
                    if off != 0 {
                        this.asm.add_ri(true, dst_gp, off as i32);
                    }
                };

                // Helper emitting one 128-bit chunk `c` (`off + 16*c`) in VEX/EVEX (`has_avx2`) or SSE2.
                let emit_chunk_128 = |this: &mut Self, c: u32| {
                    let delta = c * 16;
                    for &step in &desc.steps {
                        match step {
                            WideStep::Load {
                                dst_slot,
                                load_idx,
                                offset,
                            } => {
                                let m = mem_at(this, load_vals[load_idx as usize], offset + delta);
                                if this.isa.has_avx2 {
                                    this.asm.vmovdqu_xm(slot_reg(dst_slot), m);
                                } else {
                                    this.asm.movdqu_xm(slot_reg(dst_slot), m);
                                }
                            }
                            WideStep::Broadcast {
                                dst_slot,
                                bcast_idx,
                            } => {
                                let d = slot_reg(dst_slot);
                                let br = this.fp_read(bcast_vals[bcast_idx as usize], d);
                                if br != d {
                                    this.asm.movaps_rr(d, br);
                                }
                            }
                            WideStep::Bin {
                                op,
                                dst_slot,
                                lhs_slot,
                                rhs_slot,
                            } => {
                                let d = slot_reg(dst_slot);
                                let l = slot_reg(lhs_slot);
                                let r = slot_reg(rhs_slot);
                                if this.isa.has_avx2 {
                                    match op {
                                        WideStepOp::F32Add => this.asm.vaddps_xxx(d, l, r),
                                        WideStepOp::F32Sub => this.asm.vsubps_xxx(d, l, r),
                                        WideStepOp::F32Mul => this.asm.vmulps_xxx(d, l, r),
                                        WideStepOp::F32Div => this.asm.vdivps_xxx(d, l, r),
                                        WideStepOp::F64Add => this.asm.vaddpd_xxx(d, l, r),
                                        WideStepOp::F64Sub => this.asm.vsubpd_xxx(d, l, r),
                                        WideStepOp::F64Mul => this.asm.vmulpd_xxx(d, l, r),
                                        WideStepOp::F64Div => this.asm.vdivpd_xxx(d, l, r),
                                        WideStepOp::I32Add => this.asm.vpaddd_xxx(d, l, r),
                                        WideStepOp::I32Sub => this.asm.vpsubd_xxx(d, l, r),
                                        WideStepOp::I32Mul => this.asm.vpmulld_xxx(d, l, r),
                                        WideStepOp::I64Add => this.asm.vpaddq_xxx(d, l, r),
                                        WideStepOp::I64Sub => this.asm.vpsubq_xxx(d, l, r),
                                        WideStepOp::VAnd => this.asm.vpand_xxx(d, l, r),
                                        WideStepOp::VOr => this.asm.vpor_xxx(d, l, r),
                                        WideStepOp::VXor => this.asm.vpxor_xxx(d, l, r),
                                        WideStepOp::F32CanonNan => {
                                            if this.isa.has_avx512 {
                                                this.asm.vcmpps_k1_evex(0, l, l, 3);
                                                this.asm.vmovaps_k1_evex(0, d, r);
                                            } else {
                                                this.asm.vcmpps_xxxi(Xmm::Xmm0, l, l, 0);
                                                this.asm.vblendvps_xxxx(d, r, l, Xmm::Xmm0);
                                            }
                                        }
                                        WideStepOp::F64CanonNan => {
                                            if this.isa.has_avx512 {
                                                this.asm.vcmppd_k1_evex(0, l, l, 3);
                                                this.asm.vmovapd_k1_evex(0, d, r);
                                            } else {
                                                this.asm.vcmppd_xxxi(Xmm::Xmm0, l, l, 0);
                                                this.asm.vblendvpd_xxxx(d, r, l, Xmm::Xmm0);
                                            }
                                        }
                                        _ => unreachable!(),
                                    }
                                } else {
                                    // SSE2: `d == l` and `r == 1 - d` (and `Xmm0` is clobbered).
                                    debug_assert_eq!(d, l);
                                    match op {
                                        WideStepOp::F32Add => this.asm.addps(d, r),
                                        WideStepOp::F32Sub => this.asm.subps(d, r),
                                        WideStepOp::F32Mul => this.asm.mulps(d, r),
                                        WideStepOp::F32Div => this.asm.divps(d, r),
                                        WideStepOp::F64Add => this.asm.addpd(d, r),
                                        WideStepOp::F64Sub => this.asm.subpd(d, r),
                                        WideStepOp::F64Mul => this.asm.mulpd(d, r),
                                        WideStepOp::F64Div => this.asm.divpd(d, r),
                                        WideStepOp::I32Add => this.asm.paddd(d, r),
                                        WideStepOp::I32Sub => this.asm.psubd(d, r),
                                        WideStepOp::I32Mul => this.asm.pmulld(d, r),
                                        WideStepOp::I64Add => this.asm.paddq(d, r),
                                        WideStepOp::I64Sub => this.asm.psubq(d, r),
                                        WideStepOp::VAnd => this.asm.pand(d, r),
                                        WideStepOp::VOr => this.asm.por(d, r),
                                        WideStepOp::VXor => this.asm.pxor(d, r),
                                        WideStepOp::F32CanonNan => {
                                            this.asm.movaps_rr(Xmm::Xmm0, d);
                                            this.asm.cmpps(Xmm::Xmm0, d, 0);
                                            this.asm.pxor(d, r);
                                            this.asm.pand(d, Xmm::Xmm0);
                                            this.asm.pxor(d, r);
                                        }
                                        WideStepOp::F64CanonNan => {
                                            this.asm.movaps_rr(Xmm::Xmm0, d);
                                            this.asm.cmppd(Xmm::Xmm0, d, 0);
                                            this.asm.pxor(d, r);
                                            this.asm.pand(d, Xmm::Xmm0);
                                            this.asm.pxor(d, r);
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                            }
                            WideStep::BinMem {
                                op,
                                dst_slot,
                                lhs_slot,
                                load_idx,
                                offset,
                            } => {
                                let d = slot_reg(dst_slot);
                                let l = slot_reg(lhs_slot);
                                let m = mem_at(this, load_vals[load_idx as usize], offset + delta);
                                if this.isa.has_avx2 {
                                    match op {
                                        WideStepOp::F32Add => this.asm.vaddps_xxm(d, l, m),
                                        WideStepOp::F32Sub => this.asm.vsubps_xxm(d, l, m),
                                        WideStepOp::F32Mul => this.asm.vmulps_xxm(d, l, m),
                                        WideStepOp::F32Div => this.asm.vdivps_xxm(d, l, m),
                                        WideStepOp::F64Add => this.asm.vaddpd_xxm(d, l, m),
                                        WideStepOp::F64Sub => this.asm.vsubpd_xxm(d, l, m),
                                        WideStepOp::F64Mul => this.asm.vmulpd_xxm(d, l, m),
                                        WideStepOp::F64Div => this.asm.vdivpd_xxm(d, l, m),
                                        WideStepOp::I32Add => this.asm.vpaddd_xxm(d, l, m),
                                        WideStepOp::I32Sub => this.asm.vpsubd_xxm(d, l, m),
                                        WideStepOp::I32Mul => this.asm.vpmulld_xxm(d, l, m),
                                        WideStepOp::I64Add => this.asm.vpaddq_xxm(d, l, m),
                                        WideStepOp::I64Sub => this.asm.vpsubq_xxm(d, l, m),
                                        WideStepOp::VAnd => this.asm.vpand_xxm(d, l, m),
                                        WideStepOp::VOr => this.asm.vpor_xxm(d, l, m),
                                        WideStepOp::VXor => this.asm.vpxor_xxm(d, l, m),
                                        _ => unreachable!(),
                                    }
                                } else {
                                    debug_assert_eq!(d, l);
                                    this.asm.movdqu_xm(Xmm::Xmm0, m);
                                    match op {
                                        WideStepOp::F32Add => this.asm.addps(d, Xmm::Xmm0),
                                        WideStepOp::F32Sub => this.asm.subps(d, Xmm::Xmm0),
                                        WideStepOp::F32Mul => this.asm.mulps(d, Xmm::Xmm0),
                                        WideStepOp::F32Div => this.asm.divps(d, Xmm::Xmm0),
                                        WideStepOp::F64Add => this.asm.addpd(d, Xmm::Xmm0),
                                        WideStepOp::F64Sub => this.asm.subpd(d, Xmm::Xmm0),
                                        WideStepOp::F64Mul => this.asm.mulpd(d, Xmm::Xmm0),
                                        WideStepOp::F64Div => this.asm.divpd(d, Xmm::Xmm0),
                                        WideStepOp::I32Add => this.asm.paddd(d, Xmm::Xmm0),
                                        WideStepOp::I32Sub => this.asm.psubd(d, Xmm::Xmm0),
                                        WideStepOp::I32Mul => this.asm.pmulld(d, Xmm::Xmm0),
                                        WideStepOp::I64Add => this.asm.paddq(d, Xmm::Xmm0),
                                        WideStepOp::I64Sub => this.asm.psubq(d, Xmm::Xmm0),
                                        WideStepOp::VAnd => this.asm.pand(d, Xmm::Xmm0),
                                        WideStepOp::VOr => this.asm.por(d, Xmm::Xmm0),
                                        WideStepOp::VXor => this.asm.pxor(d, Xmm::Xmm0),
                                        _ => unreachable!(),
                                    }
                                }
                            }
                            WideStep::TerMem {
                                op,
                                acc_slot,
                                a_slot,
                                load_idx,
                                offset,
                            } => {
                                let acc = slot_reg(acc_slot);
                                let a = slot_reg(a_slot);
                                let m = mem_at(this, load_vals[load_idx as usize], offset + delta);
                                if this.isa.has_avx2 {
                                    match op {
                                        WideStepOp::F32Madd => this.asm.vfmadd231ps_xxm(acc, a, m),
                                        WideStepOp::F32Nmadd => {
                                            this.asm.vfnmadd231ps_xxm(acc, a, m)
                                        }
                                        WideStepOp::F64Madd => this.asm.vfmadd231pd_xxm(acc, a, m),
                                        WideStepOp::F64Nmadd => {
                                            this.asm.vfnmadd231pd_xxm(acc, a, m)
                                        }
                                        _ => unreachable!(),
                                    }
                                } else {
                                    this.asm.movdqu_xm(Xmm::Xmm0, m);
                                    match op {
                                        WideStepOp::F32Madd => {
                                            this.asm.mulps(Xmm::Xmm0, a);
                                            this.asm.addps(acc, Xmm::Xmm0);
                                        }
                                        WideStepOp::F32Nmadd => {
                                            this.asm.mulps(Xmm::Xmm0, a);
                                            this.asm.xmm_rip_op(
                                                None,
                                                0x57,
                                                Xmm::Xmm0,
                                                RelocTarget::Rodata(this.ro.f32_neg),
                                            );
                                            this.asm.addps(acc, Xmm::Xmm0);
                                        }
                                        WideStepOp::F64Madd => {
                                            this.asm.mulpd(Xmm::Xmm0, a);
                                            this.asm.addpd(acc, Xmm::Xmm0);
                                        }
                                        WideStepOp::F64Nmadd => {
                                            this.asm.mulpd(Xmm::Xmm0, a);
                                            this.asm.xmm_rip_op(
                                                Some(0x66),
                                                0x57,
                                                Xmm::Xmm0,
                                                RelocTarget::Rodata(this.ro.f64_neg),
                                            );
                                            this.asm.addpd(acc, Xmm::Xmm0);
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                            }
                        }
                    }
                };

                if !self.isa.has_avx2 {
                    // Portable SSE2 (`x64-v2`) path: exact original chunk order (or buffered for `buffer_all_loads`).
                    if desc.buffer_all_loads {
                        emit_chunk_128(self, 0);
                        self.asm.movdqu_mx(
                            Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                            slot_reg(desc.result_slot),
                        );
                        emit_chunk_128(self, 1);
                        self.asm.movdqu_xm(
                            Xmm::Xmm0,
                            Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                        );
                        let m0 = mem_at(self, dst_val, desc.dst_off);
                        self.asm.movdqu_mx(m0, Xmm::Xmm0);
                        let m1 = mem_at(self, dst_val, desc.dst_off + 16);
                        self.asm.movdqu_mx(m1, slot_reg(desc.result_slot));
                    } else {
                        for j in 0..u32::from(desc.chunks) {
                            let c = if desc.descending {
                                u32::from(desc.chunks) - 1 - j
                            } else {
                                j
                            };
                            emit_chunk_128(self, c);
                            let m = mem_at(self, dst_val, desc.dst_off + c * 16);
                            self.asm.movdqu_mx(m, slot_reg(desc.result_slot));
                        }
                    }
                } else {
                    // Wide AVX-512 (`ZMM`, 64 B) / AVX2 (`YMM`, 32 B) path with optional runtime overlap guard.
                    let width = u32::from(desc.chunks) * 16;
                    let dyn_checks: Vec<(Val, u32)> = if desc.need_overlap_check {
                        load_vals
                            .iter()
                            .copied()
                            .zip(desc.load_offs.iter().copied())
                            .filter(|&(la, lo)| {
                                if la == dst_val {
                                    let identical = lo == desc.dst_off;
                                    let disjoint = u64::from(lo) + u64::from(width)
                                        <= u64::from(desc.dst_off)
                                        || u64::from(desc.dst_off) + u64::from(width)
                                            <= u64::from(lo);
                                    !(identical || disjoint)
                                } else {
                                    true
                                }
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let lbl_slow = if !dyn_checks.is_empty() {
                        Some(self.asm.new_label())
                    } else {
                        None
                    };
                    let lbl_done = if !dyn_checks.is_empty() {
                        Some(self.asm.new_label())
                    } else {
                        None
                    };
                    if let Some(slow) = lbl_slow {
                        load_eff_into(self, dst_val, desc.dst_off, SCRATCH_GP1);
                        for (la, lo) in dyn_checks {
                            let ok_lbl = self.asm.new_label();
                            load_eff_into(self, la, lo, SCRATCH_GP2);
                            self.asm.sub_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                            self.asm.jcc(Cond::E, ok_lbl);
                            self.asm.add_ri(true, SCRATCH_GP2, (width - 1) as i32);
                            self.asm.cmp_ri(true, SCRATCH_GP2, (2 * width - 1) as i32);
                            self.asm.jcc(Cond::B, slow);
                            self.asm.bind(ok_lbl);
                        }
                    }

                    if self.isa.has_avx512 && desc.chunks == 4 {
                        // Single 512-bit `ZMM` pass (64 bytes!).
                        for &step in &desc.steps {
                            match step {
                                WideStep::Load {
                                    dst_slot,
                                    load_idx,
                                    offset,
                                } => {
                                    let m = mem_at(self, load_vals[load_idx as usize], offset);
                                    self.asm.vmovups_zm(slot_reg(dst_slot), m);
                                }
                                WideStep::Broadcast {
                                    dst_slot,
                                    bcast_idx,
                                } => {
                                    let d = slot_reg(dst_slot);
                                    let br = self.fp_read(bcast_vals[bcast_idx as usize], d);
                                    self.asm.vshufi32x4_zzz(d, br, br, 0x00);
                                }
                                WideStep::Bin {
                                    op,
                                    dst_slot,
                                    lhs_slot,
                                    rhs_slot,
                                } => {
                                    let d = slot_reg(dst_slot);
                                    let l = slot_reg(lhs_slot);
                                    let r = slot_reg(rhs_slot);
                                    match op {
                                        WideStepOp::F32Add => self.asm.vaddps_zzz(d, l, r),
                                        WideStepOp::F32Sub => self.asm.vsubps_zzz(d, l, r),
                                        WideStepOp::F32Mul => self.asm.vmulps_zzz(d, l, r),
                                        WideStepOp::F32Div => self.asm.vdivps_zzz(d, l, r),
                                        WideStepOp::F64Add => self.asm.vaddpd_zzz(d, l, r),
                                        WideStepOp::F64Sub => self.asm.vsubpd_zzz(d, l, r),
                                        WideStepOp::F64Mul => self.asm.vmulpd_zzz(d, l, r),
                                        WideStepOp::F64Div => self.asm.vdivpd_zzz(d, l, r),
                                        WideStepOp::I32Add => self.asm.vpaddd_zzz(d, l, r),
                                        WideStepOp::I32Sub => self.asm.vpsubd_zzz(d, l, r),
                                        WideStepOp::I32Mul => self.asm.vpmulld_zzz(d, l, r),
                                        WideStepOp::I64Add => self.asm.vpaddq_zzz(d, l, r),
                                        WideStepOp::I64Sub => self.asm.vpsubq_zzz(d, l, r),
                                        WideStepOp::VAnd => self.asm.vpandd_zzz(d, l, r),
                                        WideStepOp::VOr => self.asm.vpord_zzz(d, l, r),
                                        WideStepOp::VXor => self.asm.vpxord_zzz(d, l, r),
                                        WideStepOp::F32CanonNan => {
                                            self.asm.vcmpps_k1_evex(2, l, l, 3);
                                            self.asm.vmovaps_k1_evex(2, d, r);
                                        }
                                        WideStepOp::F64CanonNan => {
                                            self.asm.vcmppd_k1_evex(2, l, l, 3);
                                            self.asm.vmovapd_k1_evex(2, d, r);
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                                WideStep::BinMem {
                                    op,
                                    dst_slot,
                                    lhs_slot,
                                    load_idx,
                                    offset,
                                } => {
                                    let d = slot_reg(dst_slot);
                                    let l = slot_reg(lhs_slot);
                                    let m = mem_at(self, load_vals[load_idx as usize], offset);
                                    match op {
                                        WideStepOp::F32Add => self.asm.vaddps_zzm(d, l, m),
                                        WideStepOp::F32Sub => self.asm.vsubps_zzm(d, l, m),
                                        WideStepOp::F32Mul => self.asm.vmulps_zzm(d, l, m),
                                        WideStepOp::F32Div => self.asm.vdivps_zzm(d, l, m),
                                        WideStepOp::F64Add => self.asm.vaddpd_zzm(d, l, m),
                                        WideStepOp::F64Sub => self.asm.vsubpd_zzm(d, l, m),
                                        WideStepOp::F64Mul => self.asm.vmulpd_zzm(d, l, m),
                                        WideStepOp::F64Div => self.asm.vdivpd_zzm(d, l, m),
                                        WideStepOp::I32Add => self.asm.vpaddd_zzm(d, l, m),
                                        WideStepOp::I32Sub => self.asm.vpsubd_zzm(d, l, m),
                                        WideStepOp::I32Mul => self.asm.vpmulld_zzm(d, l, m),
                                        WideStepOp::I64Add => self.asm.vpaddq_zzm(d, l, m),
                                        WideStepOp::I64Sub => self.asm.vpsubq_zzm(d, l, m),
                                        WideStepOp::VAnd => self.asm.vpandd_zzm(d, l, m),
                                        WideStepOp::VOr => self.asm.vpord_zzm(d, l, m),
                                        WideStepOp::VXor => self.asm.vpxord_zzm(d, l, m),
                                        _ => unreachable!(),
                                    }
                                }
                                WideStep::TerMem {
                                    op,
                                    acc_slot,
                                    a_slot,
                                    load_idx,
                                    offset,
                                } => {
                                    let acc = slot_reg(acc_slot);
                                    let a = slot_reg(a_slot);
                                    let m = mem_at(self, load_vals[load_idx as usize], offset);
                                    match op {
                                        WideStepOp::F32Madd => self.asm.vfmadd231ps_zzm(acc, a, m),
                                        WideStepOp::F32Nmadd => {
                                            self.asm.vfnmadd231ps_zzm(acc, a, m)
                                        }
                                        WideStepOp::F64Madd => self.asm.vfmadd231pd_zzm(acc, a, m),
                                        WideStepOp::F64Nmadd => {
                                            self.asm.vfnmadd231pd_zzm(acc, a, m)
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                            }
                        }
                        let mdst = mem_at(self, dst_val, desc.dst_off);
                        self.asm.vmovups_mz(mdst, slot_reg(desc.result_slot));
                    } else {
                        // 256-bit `YMM` passes (`1` pass for `chunks == 2`, `2` passes for `chunks == 4` on `x64-v3`).
                        let passes = u32::from(desc.chunks) / 2;
                        for pass in 0..passes {
                            let delta = pass * 32;
                            for &step in &desc.steps {
                                match step {
                                    WideStep::Load {
                                        dst_slot,
                                        load_idx,
                                        offset,
                                    } => {
                                        let m = mem_at(
                                            self,
                                            load_vals[load_idx as usize],
                                            offset + delta,
                                        );
                                        self.asm.vmovups_ym(slot_reg(dst_slot), m);
                                    }
                                    WideStep::Broadcast {
                                        dst_slot,
                                        bcast_idx,
                                    } => {
                                        let d = slot_reg(dst_slot);
                                        let br = self.fp_read(bcast_vals[bcast_idx as usize], d);
                                        if self.isa.has_avx512 {
                                            self.asm.vinsertf32x4_yyx(d, br, br, 1);
                                        } else {
                                            self.asm.vinsertf128_yyx(d, br, br, 1);
                                        }
                                    }
                                    WideStep::Bin {
                                        op,
                                        dst_slot,
                                        lhs_slot,
                                        rhs_slot,
                                    } => {
                                        let d = slot_reg(dst_slot);
                                        let l = slot_reg(lhs_slot);
                                        let r = slot_reg(rhs_slot);
                                        match op {
                                            WideStepOp::F32Add => self.asm.vaddps_yyy(d, l, r),
                                            WideStepOp::F32Sub => self.asm.vsubps_yyy(d, l, r),
                                            WideStepOp::F32Mul => self.asm.vmulps_yyy(d, l, r),
                                            WideStepOp::F32Div => self.asm.vdivps_yyy(d, l, r),
                                            WideStepOp::F64Add => self.asm.vaddpd_yyy(d, l, r),
                                            WideStepOp::F64Sub => self.asm.vsubpd_yyy(d, l, r),
                                            WideStepOp::F64Mul => self.asm.vmulpd_yyy(d, l, r),
                                            WideStepOp::F64Div => self.asm.vdivpd_yyy(d, l, r),
                                            WideStepOp::I32Add => self.asm.vpaddd_yyy(d, l, r),
                                            WideStepOp::I32Sub => self.asm.vpsubd_yyy(d, l, r),
                                            WideStepOp::I32Mul => self.asm.vpmulld_yyy(d, l, r),
                                            WideStepOp::I64Add => self.asm.vpaddq_yyy(d, l, r),
                                            WideStepOp::I64Sub => self.asm.vpsubq_yyy(d, l, r),
                                            WideStepOp::VAnd => self.asm.vpand_yyy(d, l, r),
                                            WideStepOp::VOr => self.asm.vpor_yyy(d, l, r),
                                            WideStepOp::VXor => self.asm.vpxor_yyy(d, l, r),
                                            WideStepOp::F32CanonNan => {
                                                if self.isa.has_avx512 {
                                                    self.asm.vcmpps_k1_evex(1, l, l, 3);
                                                    self.asm.vmovaps_k1_evex(1, d, r);
                                                } else {
                                                    self.asm.vcmpeqps_yyy(Xmm::Xmm0, l, l);
                                                    self.asm.vblendvps_yyyy(d, r, l, Xmm::Xmm0);
                                                }
                                            }
                                            WideStepOp::F64CanonNan => {
                                                if self.isa.has_avx512 {
                                                    self.asm.vcmppd_k1_evex(1, l, l, 3);
                                                    self.asm.vmovapd_k1_evex(1, d, r);
                                                } else {
                                                    self.asm.vcmpeqpd_yyy(Xmm::Xmm0, l, l);
                                                    self.asm.vblendvpd_yyyy(d, r, l, Xmm::Xmm0);
                                                }
                                            }
                                            _ => unreachable!(),
                                        }
                                    }
                                    WideStep::BinMem {
                                        op,
                                        dst_slot,
                                        lhs_slot,
                                        load_idx,
                                        offset,
                                    } => {
                                        let d = slot_reg(dst_slot);
                                        let l = slot_reg(lhs_slot);
                                        let m = mem_at(
                                            self,
                                            load_vals[load_idx as usize],
                                            offset + delta,
                                        );
                                        match op {
                                            WideStepOp::F32Add => self.asm.vaddps_yym(d, l, m),
                                            WideStepOp::F32Sub => self.asm.vsubps_yym(d, l, m),
                                            WideStepOp::F32Mul => self.asm.vmulps_yym(d, l, m),
                                            WideStepOp::F32Div => self.asm.vdivps_yym(d, l, m),
                                            WideStepOp::F64Add => self.asm.vaddpd_yym(d, l, m),
                                            WideStepOp::F64Sub => self.asm.vsubpd_yym(d, l, m),
                                            WideStepOp::F64Mul => self.asm.vmulpd_yym(d, l, m),
                                            WideStepOp::F64Div => self.asm.vdivpd_yym(d, l, m),
                                            WideStepOp::I32Add => self.asm.vpaddd_yym(d, l, m),
                                            WideStepOp::I32Sub => self.asm.vpsubd_yym(d, l, m),
                                            WideStepOp::I32Mul => self.asm.vpmulld_yym(d, l, m),
                                            WideStepOp::I64Add => self.asm.vpaddq_yym(d, l, m),
                                            WideStepOp::I64Sub => self.asm.vpsubq_yym(d, l, m),
                                            WideStepOp::VAnd => self.asm.vpand_yym(d, l, m),
                                            WideStepOp::VOr => self.asm.vpor_yym(d, l, m),
                                            WideStepOp::VXor => self.asm.vpxor_yym(d, l, m),
                                            _ => unreachable!(),
                                        }
                                    }
                                    WideStep::TerMem {
                                        op,
                                        acc_slot,
                                        a_slot,
                                        load_idx,
                                        offset,
                                    } => {
                                        let acc = slot_reg(acc_slot);
                                        let a = slot_reg(a_slot);
                                        let m = mem_at(
                                            self,
                                            load_vals[load_idx as usize],
                                            offset + delta,
                                        );
                                        match op {
                                            WideStepOp::F32Madd => {
                                                self.asm.vfmadd231ps_yym(acc, a, m)
                                            }
                                            WideStepOp::F32Nmadd => {
                                                self.asm.vfnmadd231ps_yym(acc, a, m)
                                            }
                                            WideStepOp::F64Madd => {
                                                self.asm.vfmadd231pd_yym(acc, a, m)
                                            }
                                            WideStepOp::F64Nmadd => {
                                                self.asm.vfnmadd231pd_yym(acc, a, m)
                                            }
                                            _ => unreachable!(),
                                        }
                                    }
                                }
                            }
                            let mdst = mem_at(self, dst_val, desc.dst_off + delta);
                            self.asm.vmovups_my(mdst, slot_reg(desc.result_slot));
                        }
                    }
                    if let (Some(slow), Some(done)) = (lbl_slow, lbl_done) {
                        self.asm.bind(done);
                        self.wide_slow_tramps.push((slow, done, desc_idx, args));
                    }
                }
            }
            Op::V128Splat { kind, val } => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                if kind.scalar_ty().is_fp() {
                    let sr = self.fp_read(val, SCRATCH_FP1);
                    crate::x64::simd_lower::emit_v128_splat(
                        &mut self.asm,
                        kind,
                        d,
                        None,
                        Some(sr),
                        self.isa,
                    );
                } else {
                    let vr = self.gp_read(val, SCRATCH_GP1);
                    crate::x64::simd_lower::emit_v128_splat(
                        &mut self.asm,
                        kind,
                        d,
                        Some(vr),
                        None,
                        self.isa,
                    );
                }
                self.fp_commit(r, d);
            }
            Op::V128ExtractLane { kind, v, lane } => {
                let r = res.unwrap();
                let vr = self.fp_read(v, SCRATCH_FP1);
                if kind.scalar_ty().is_fp() {
                    let d = self.fp_write_reg(r);
                    crate::x64::simd_lower::emit_v128_extract_lane(
                        &mut self.asm,
                        kind,
                        vr,
                        lane,
                        None,
                        Some(d),
                        self.isa.has_avx2,
                    );
                    self.fp_commit(r, d);
                } else {
                    let d = self.gp_write_reg(r);
                    crate::x64::simd_lower::emit_v128_extract_lane(
                        &mut self.asm,
                        kind,
                        vr,
                        lane,
                        Some(d),
                        None,
                        self.isa.has_avx2,
                    );
                    self.gp_commit(r, d);
                }
            }
            Op::V128ReplaceLane { kind, v, x, lane } => {
                let r = res.unwrap();
                let d = self.fp_write_reg(r);
                if kind.scalar_ty().is_fp() {
                    let vr = self.fp_read(v, SCRATCH_FP1);
                    let xr = self.fp_read(x, SCRATCH_FP2);
                    crate::x64::simd_lower::emit_v128_replace_lane(
                        &mut self.asm,
                        kind,
                        d,
                        vr,
                        lane,
                        None,
                        Some(xr),
                        self.isa,
                    );
                } else {
                    let vr = self.fp_read(v, SCRATCH_FP1);
                    let xr = self.gp_read(x, SCRATCH_GP1);
                    crate::x64::simd_lower::emit_v128_replace_lane(
                        &mut self.asm,
                        kind,
                        d,
                        vr,
                        lane,
                        Some(xr),
                        None,
                        self.isa,
                    );
                }
                self.fp_commit(r, d);
            }
            Op::V128Shuffle { a, b, lanes_idx } => {
                let r = res.unwrap();
                let lanes = self.ir.v128_consts[lanes_idx as usize];
                let ar = self.fp_read(a, SCRATCH_FP1);
                let br = self.fp_read(b, SCRATCH_FP2);
                let d = self.fp_write_reg(r);
                crate::x64::simd_lower::emit_v128_shuffle(
                    &mut self.asm,
                    d,
                    ar,
                    br,
                    &lanes,
                    self.isa,
                );
                self.fp_commit(r, d);
            }
            Op::V128Un { op, a } => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    op,
                    0xfd62 | 0xfd67
                        ..=0xfd6a
                            | 0xfd74
                            | 0xfd75
                            | 0xfd7a
                            | 0xfd94
                            | 0xfdf8
                            | 0xfdf9
                            | 0xfdfc
                            | 0xfdfd
                ) || (!self.isa.has_avx512 && op == 0xfd4d);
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
                crate::x64::simd_lower::emit_v128_un_full(
                    &mut self.asm,
                    op,
                    d,
                    ar,
                    self.ro,
                    self.isa,
                )?;
                self.fp_commit(r, d);
            }
            Op::V128Bin { op, a, b } => {
                let r = res.unwrap();
                let need_low16 = matches!(
                    op,
                    0xfd23..=0xfd4c
                        | 0xfd82
                        | 0xfdd5..=0xfddb
                        | 0xfde8
                        | 0xfde9
                        | 0xfdf4
                        | 0xfdf5
                );
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                if self.isa.has_avx2 && !need_low16 {
                    // Fold spilled stack RHS (or commutative integer/bitwise LHS) directly into a 3-address VEX/EVEX memory operand!
                    if let Loc::Spill(boff) = self.loc(b) {
                        let ar = self.fp_read(a, SCRATCH_FP1);
                        if crate::x64::simd_lower::try_emit_v128_bin_mem_vex(
                            &mut self.asm,
                            op,
                            d,
                            ar,
                            Mem::base_disp(Gp::Rsp, boff),
                        ) {
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                    } else if crate::x64::simd_lower::is_bitexact_commutative_v128_bin(op)
                        && let Loc::Spill(aoff) = self.loc(a)
                    {
                        let br = self.fp_read(b, SCRATCH_FP1);
                        if crate::x64::simd_lower::try_emit_v128_bin_mem_vex(
                            &mut self.asm,
                            op,
                            d,
                            br,
                            Mem::base_disp(Gp::Rsp, aoff),
                        ) {
                            self.fp_commit(r, d);
                            return Ok(());
                        }
                    }
                }
                let ar = if need_low16 {
                    self.fp_read_low16(a, SCRATCH_FP1)
                } else {
                    self.fp_read(a, SCRATCH_FP1)
                };
                let br = if need_low16 {
                    self.fp_read_low16(b, SCRATCH_FP2)
                } else {
                    self.fp_read(b, SCRATCH_FP2)
                };
                crate::x64::simd_lower::emit_v128_bin_full(&mut self.asm, op, d, ar, br, self.isa)?;
                self.fp_commit(r, d);
            }
            Op::V128Ternary { op, a, b, c } if matches!(op, 0xfa05..=0xfa08) => {
                // Wasm 3.0 relaxed FMA: `±(a * b) + c` (`0xfa05`=f32 madd, `0xfa06`=f32 nmadd,
                // `0xfa07`=f64 madd, `0xfa08`=f64 nmadd). Hardware FMA3 on `x64-v3`/`x64-v4`;
                // SSE2 unfused `mul + add` fallback on `x64-v2`.
                let r = res.unwrap();
                let is64 = op >= 0xfa07;
                let is_neg = (op & 1) == 0;
                let d = self.fp_write_reg(r);
                if self.isa.has_avx2 {
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    match self.loc(c) {
                        Loc::Xmm(cx) => {
                            if d == cx {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd231ps(d, ar, br),
                                    (false, true) => self.asm.vfnmadd231ps(d, ar, br),
                                    (true, false) => self.asm.vfmadd231pd(d, ar, br),
                                    (true, true) => self.asm.vfnmadd231pd(d, ar, br),
                                }
                            } else if d == ar {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps(d, br, cx),
                                    (false, true) => self.asm.vfnmadd213ps(d, br, cx),
                                    (true, false) => self.asm.vfmadd213pd(d, br, cx),
                                    (true, true) => self.asm.vfnmadd213pd(d, br, cx),
                                }
                            } else if d == br {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps(d, ar, cx),
                                    (false, true) => self.asm.vfnmadd213ps(d, ar, cx),
                                    (true, false) => self.asm.vfmadd213pd(d, ar, cx),
                                    (true, true) => self.asm.vfnmadd213pd(d, ar, cx),
                                }
                            } else {
                                self.asm.vmovaps_rr(d, cx);
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd231ps(d, ar, br),
                                    (false, true) => self.asm.vfnmadd231ps(d, ar, br),
                                    (true, false) => self.asm.vfmadd231pd(d, ar, br),
                                    (true, true) => self.asm.vfnmadd231pd(d, ar, br),
                                }
                            }
                        }
                        Loc::Spill(coff) => {
                            let cm = Mem::base_disp(Gp::Rsp, coff);
                            if d == ar {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps_xxm(d, br, cm),
                                    (false, true) => self.asm.vfnmadd213ps_xxm(d, br, cm),
                                    (true, false) => self.asm.vfmadd213pd_xxm(d, br, cm),
                                    (true, true) => self.asm.vfnmadd213pd_xxm(d, br, cm),
                                }
                            } else if d == br {
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd213ps_xxm(d, ar, cm),
                                    (false, true) => self.asm.vfnmadd213ps_xxm(d, ar, cm),
                                    (true, false) => self.asm.vfmadd213pd_xxm(d, ar, cm),
                                    (true, true) => self.asm.vfnmadd213pd_xxm(d, ar, cm),
                                }
                            } else {
                                self.asm.vmovdqu_xm(d, cm);
                                match (is64, is_neg) {
                                    (false, false) => self.asm.vfmadd231ps(d, ar, br),
                                    (false, true) => self.asm.vfnmadd231ps(d, ar, br),
                                    (true, false) => self.asm.vfmadd231pd(d, ar, br),
                                    (true, true) => self.asm.vfnmadd231pd(d, ar, br),
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                } else {
                    // SSE2 (`x64-v2`) fallback: `(is_neg ? -a : a) * b + c` (100% alias-safe via `ctx_v128_tmp`).
                    let cr = self.fp_read(c, SCRATCH_FP2);
                    self.asm
                        .movdqu_mx(Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128), cr);
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let mul_op = if is64 { 0xfdf2 } else { 0xfde6 };
                    let add_op = if is64 { 0xfdf0 } else { 0xfde4 };
                    if is_neg {
                        // Compute `d = (-a) * b` without clobbering `b` if `d == b`
                        let b_save = if d == br {
                            self.asm.movaps_rr(SCRATCH_FP2, br);
                            SCRATCH_FP2
                        } else {
                            br
                        };
                        self.asm.movaps_rr(d, ar);
                        if is64 {
                            self.asm.xmm_rip_op(
                                Some(0x66),
                                0x57,
                                d,
                                RelocTarget::Rodata(self.ro.f64_neg),
                            );
                        } else {
                            self.asm.xmm_rip_op(
                                None,
                                0x57,
                                d,
                                RelocTarget::Rodata(self.ro.f32_neg),
                            );
                        }
                        crate::x64::simd_lower::emit_v128_bin_full(
                            &mut self.asm,
                            mul_op,
                            d,
                            d,
                            b_save,
                            self.isa,
                        )?;
                    } else {
                        crate::x64::simd_lower::emit_v128_bin_full(
                            &mut self.asm,
                            mul_op,
                            d,
                            ar,
                            br,
                            self.isa,
                        )?;
                    }
                    self.asm.movdqu_xm(
                        SCRATCH_FP2,
                        Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128),
                    );
                    crate::x64::simd_lower::emit_v128_bin_full(
                        &mut self.asm,
                        add_op,
                        d,
                        d,
                        SCRATCH_FP2,
                        self.isa,
                    )?;
                }
                self.fp_commit(r, d);
            }
            Op::V128Ternary { op: _, a, b, c } => {
                let r = res.unwrap();
                if self.isa.has_avx512
                    && let Loc::Xmm(cx) = self.loc(c)
                {
                    let ar = self.fp_read(a, SCRATCH_FP1);
                    let br = self.fp_read(b, SCRATCH_FP2);
                    let d = self.fp_write_reg(r);
                    if d == ar {
                        self.asm.vpternlogd_xxx(d, br, cx, 0xe4);
                    } else if d == br {
                        self.asm.vpternlogd_xxx(d, ar, cx, 0xd8);
                    } else if d == cx {
                        self.asm.vpternlogd_xxx(d, ar, br, 0xca);
                    } else {
                        self.asm.movaps_rr(d, ar);
                        self.asm.vpternlogd_xxx(d, br, cx, 0xe4);
                    }
                    self.fp_commit(r, d);
                    return Ok(());
                }
                let c_in_tmp = if let Loc::Xmm(cx) = self.loc(c) {
                    let _ = cx;
                    false
                } else {
                    let cr = self.fp_read(c, SCRATCH_FP2);
                    self.asm
                        .movdqu_mx(Mem::base_disp(Gp::R15, crate::x64::OFF_SCRATCH_V128), cr);
                    true
                };
                let cx = match self.loc(c) {
                    Loc::Xmm(x) => x,
                    _ => SCRATCH_FP2,
                };
                let ar = self.fp_read(a, SCRATCH_FP1);
                let br = self.fp_read(b, SCRATCH_FP2);
                let d = self.fp_write_reg(r);
                crate::x64::simd_lower::emit_v128_bitselect(
                    &mut self.asm,
                    d,
                    ar,
                    br,
                    c_in_tmp,
                    cx,
                    self.isa,
                );
                self.fp_commit(r, d);
            }
            Op::V128ToI32 { op, a } => {
                let r = res.unwrap();
                let ar = self.fp_read_low16(a, SCRATCH_FP1);
                let d = self.gp_write_reg(r);
                crate::x64::simd_lower::emit_v128_to_i32(&mut self.asm, op, d, ar, self.isa)?;
                self.gp_commit(r, d);
            }
            Op::V128Shift { op, v, shift } => {
                let r = res.unwrap();
                if matches!(op, 0xfd8b..=0xfd8d | 0xfdab..=0xfdad | 0xfdcb | 0xfdcd)
                    && let Loc::Remat(RematConst::I32(c)) = self.loc(shift)
                {
                    let vr = self.fp_read(v, SCRATCH_FP1);
                    let d = self.fp_write_reg(r);
                    crate::x64::simd_lower::emit_v128_shift_imm(
                        &mut self.asm,
                        op,
                        d,
                        vr,
                        c as u32,
                        self.isa,
                    );
                    self.fp_commit(r, d);
                    return Ok(());
                }
                let need_low16 = op == 0xfd6c;
                let vr = if need_low16 {
                    self.fp_read_low16(v, SCRATCH_FP1)
                } else {
                    self.fp_read(v, SCRATCH_FP1)
                };
                let sr = self.gp_read(shift, SCRATCH_GP1);
                let d = if need_low16 {
                    self.fp_write_low16(r)
                } else {
                    self.fp_write_reg(r)
                };
                crate::x64::simd_lower::emit_v128_shift(&mut self.asm, op, d, vr, sr, self.isa)?;
                self.fp_commit(r, d);
            }
            _ => unreachable!("expected a simd opcode"),
        }
        Ok(())
    }

    /// Emits `Op::SimdOuterLoop`: outer-vectorized pure `f32` nested loop with lane masking and
    /// wrapping `i32` sum reduction across 16-wide AVX-512 (`zmm` + `k1`), 8-wide AVX2 (`ymm`),
    /// or 4-wide SSE2 (`xmm`).
    fn emit_simd_outer_loop(&mut self, desc_idx: u32, args: ValRange, res: Val) {
        use crate::x64::ir::{CmpOp, FloatBinOp, FloatUnOp, OuterSimdStep};
        const VREGS: [Xmm; 16] = [
            Xmm::Xmm0,
            Xmm::Xmm1,
            Xmm::Xmm2,
            Xmm::Xmm3,
            Xmm::Xmm4,
            Xmm::Xmm5,
            Xmm::Xmm6,
            Xmm::Xmm7,
            Xmm::Xmm8,
            Xmm::Xmm9,
            Xmm::Xmm10,
            Xmm::Xmm11,
            Xmm::Xmm12,
            Xmm::Xmm13,
            Xmm::Xmm14,
            Xmm::Xmm15,
        ];
        const V_IT: Xmm = Xmm::Xmm12;
        const V_CTRL: Xmm = Xmm::Xmm13; // v_ones on AVX-512; v_active on AVX2/SSE2
        const V_S1: Xmm = Xmm::Xmm14;
        const V_S2: Xmm = Xmm::Xmm15;

        let desc = self.ir.outer_simd_loops[desc_idx as usize].clone();
        let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
        let has_avx512 = self.isa.has_avx512;
        let has_avx2 = self.isa.has_avx2;
        let lanes: u32 = if has_avx512 {
            16
        } else if has_avx2 {
            8
        } else {
            4
        };

        // 1. Parallel-move `start_px -> Rdi`, `end_px -> Rsi`, and runtime `f32_args -> Xmm0..`.
        let gp_moves = [
            (
                MoveLoc::Gp(Gp::Rdi),
                MoveLoc::from(self.loc(arg_vals[0])),
                Ty::I32,
            ),
            (
                MoveLoc::Gp(Gp::Rsi),
                MoveLoc::from(self.loc(arg_vals[1])),
                Ty::I32,
            ),
        ];
        emit_parallel_moves(&mut self.asm, &gp_moves);
        let mut fp_moves: Vec<(MoveLoc, MoveLoc, Ty)> =
            Vec::with_capacity(desc.n_f32_args as usize);
        for k in 0..desc.n_f32_args as usize {
            fp_moves.push((
                MoveLoc::Xmm(VREGS[k]),
                MoveLoc::from(self.loc(arg_vals[2 + k])),
                Ty::F32,
            ));
        }
        emit_parallel_moves(&mut self.asm, &fp_moves);

        let lbl_done = self.asm.new_label();
        let lbl_outer = self.asm.new_label();
        let lbl_inner = self.asm.new_label();
        let lbl_inner_done = self.asm.new_label();

        // Empty-range guard (`start_px >=u end_px` -> return 0).
        self.asm.xor_rr(false, Gp::Rax, Gp::Rax);
        self.asm.cmp_rr(false, Gp::Rdi, Gp::Rsi);
        self.asm.jcc(Cond::Ae, lbl_done);
        self.asm.sub_rr(false, Gp::Rsi, Gp::Rdi); // Rsi = rem_outer = end_px - start_px >= 1

        // Helper closures for width-polymorphic vector primitives.
        let bcast_u32 = |asm: &mut Asm, dst: Xmm, bits: u32| {
            if bits == 0 {
                if has_avx512 {
                    asm.vpxord_zzz(dst, dst, dst);
                } else if has_avx2 {
                    asm.vpxor_yyy(dst, dst, dst);
                } else {
                    asm.pxor(dst, dst);
                }
                return;
            }
            asm.mov_ri32(SCRATCH_GP1, bits);
            if has_avx512 {
                asm.vmovd_xr(dst, SCRATCH_GP1);
                asm.vpbroadcastd_zx(dst, dst);
            } else if has_avx2 {
                asm.vmovd_xr(dst, SCRATCH_GP1);
                asm.vpbroadcastd_yx(dst, dst);
            } else {
                asm.movd_xr(dst, SCRATCH_GP1);
                asm.pshufd(dst, dst, 0x00);
            }
        };
        let vmove = |asm: &mut Asm, dst: Xmm, src: Xmm| {
            if dst == src {
                return;
            }
            if has_avx512 {
                asm.vmovaps_zz(dst, src);
            } else if has_avx2 {
                asm.vmovaps_yy(dst, src);
            } else {
                asm.movaps_rr(dst, src);
            }
        };

        // 2. Broadcast runtime F32 args once before the outer loop.
        for &r in VREGS.iter().take(desc.n_f32_args as usize) {
            if has_avx512 {
                self.asm.vbroadcastss_zx(r, r);
            } else if has_avx2 {
                self.asm.vbroadcastss_yx(r, r);
            } else {
                self.asm.pshufd(r, r, 0x00);
            }
        }
        if has_avx512 {
            bcast_u32(&mut self.asm, V_CTRL, 1);
        }

        // Intern `[0, 1, ..., W-1]` ramp in local rodata (16-byte aligned).
        let mut ramp_bytes = Vec::with_capacity((lanes as usize) * 4);
        for i in 0..lanes {
            ramp_bytes.extend_from_slice(&i.to_le_bytes());
        }
        let ramp_off = self.asm.add_local_rodata(16, &ramp_bytes);

        let load_ramp = |asm: &mut Asm, dst: Xmm| {
            asm.lea_rip(SCRATCH_GP1, RelocTarget::LocalRodata(ramp_off));
            if has_avx512 {
                asm.vmovdqu32_zm(dst, Mem::base(SCRATCH_GP1));
            } else if has_avx2 {
                asm.vmovdqu_ym(dst, Mem::base(SCRATCH_GP1));
            } else {
                asm.movdqu_xm(dst, Mem::base(SCRATCH_GP1));
            }
        };

        let emit_step = |asm: &mut Asm, st: OuterSimdStep| match st {
            OuterSimdStep::BcastConst { dst, const_idx } => {
                bcast_u32(
                    asm,
                    VREGS[dst as usize],
                    desc.const_f32s[const_idx as usize],
                );
            }
            OuterSimdStep::CvtPxToF32 { dst, .. } => {
                let d = VREGS[dst as usize];
                if has_avx512 {
                    asm.vmovd_xr(V_S1, Gp::Rdi);
                    asm.vpbroadcastd_zx(V_S1, V_S1);
                    load_ramp(asm, V_S2);
                    asm.vpaddd_zzz(V_S1, V_S1, V_S2);
                    asm.vcvtdq2ps_zz(d, V_S1);
                } else if has_avx2 {
                    asm.vmovd_xr(V_S1, Gp::Rdi);
                    asm.vpbroadcastd_yx(V_S1, V_S1);
                    load_ramp(asm, V_S2);
                    asm.vpaddd_yyy(V_S1, V_S1, V_S2);
                    asm.vcvtdq2ps_yy(d, V_S1);
                } else {
                    asm.movd_xr(V_S1, Gp::Rdi);
                    asm.pshufd(V_S1, V_S1, 0x00);
                    load_ramp(asm, V_S2);
                    asm.paddd(V_S1, V_S2);
                    asm.cvtdq2ps(d, V_S1);
                }
            }
            OuterSimdStep::Move { dst, src } => {
                vmove(asm, VREGS[dst as usize], VREGS[src as usize]);
            }
            OuterSimdStep::F32Bin { op, dst, lhs, rhs } => {
                let (d, l, r) = (
                    VREGS[dst as usize],
                    VREGS[lhs as usize],
                    VREGS[rhs as usize],
                );
                if has_avx512 {
                    match op {
                        FloatBinOp::Add => asm.vaddps_zzz(d, l, r),
                        FloatBinOp::Sub => asm.vsubps_zzz(d, l, r),
                        FloatBinOp::Mul => asm.vmulps_zzz(d, l, r),
                        FloatBinOp::Div => asm.vdivps_zzz(d, l, r),
                        _ => unreachable!(),
                    }
                } else if has_avx2 {
                    match op {
                        FloatBinOp::Add => asm.vaddps_yyy(d, l, r),
                        FloatBinOp::Sub => asm.vsubps_yyy(d, l, r),
                        FloatBinOp::Mul => asm.vmulps_yyy(d, l, r),
                        FloatBinOp::Div => asm.vdivps_yyy(d, l, r),
                        _ => unreachable!(),
                    }
                } else {
                    let sse_op = |asm: &mut Asm, a: Xmm, b: Xmm| match op {
                        FloatBinOp::Add => asm.addps(a, b),
                        FloatBinOp::Sub => asm.subps(a, b),
                        FloatBinOp::Mul => asm.mulps(a, b),
                        FloatBinOp::Div => asm.divps(a, b),
                        _ => unreachable!(),
                    };
                    if d == l {
                        sse_op(asm, d, r);
                    } else if d == r && matches!(op, FloatBinOp::Add | FloatBinOp::Mul) {
                        sse_op(asm, d, l);
                    } else if d == r {
                        asm.movaps_rr(V_S1, l);
                        sse_op(asm, V_S1, r);
                        asm.movaps_rr(d, V_S1);
                    } else {
                        asm.movaps_rr(d, l);
                        sse_op(asm, d, r);
                    }
                }
            }
            OuterSimdStep::F32Un { op, dst, src } => {
                let (d, s) = (VREGS[dst as usize], VREGS[src as usize]);
                match op {
                    FloatUnOp::Sqrt => {
                        if has_avx512 {
                            asm.vsqrtps_zz(d, s);
                        } else if has_avx2 {
                            asm.vsqrtps_yy(d, s);
                        } else {
                            asm.sqrtps(d, s);
                        }
                    }
                    FloatUnOp::Neg => {
                        bcast_u32(asm, V_S1, 0x8000_0000);
                        if has_avx512 {
                            asm.vpxord_zzz(d, s, V_S1);
                        } else if has_avx2 {
                            asm.vpxor_yyy(d, s, V_S1);
                        } else {
                            asm.movaps_rr(d, s);
                            asm.pxor(d, V_S1);
                        }
                    }
                    FloatUnOp::Abs => {
                        bcast_u32(asm, V_S1, 0x7fff_ffff);
                        if has_avx512 {
                            asm.vpandd_zzz(d, s, V_S1);
                        } else if has_avx2 {
                            asm.vpand_yyy(d, s, V_S1);
                        } else {
                            asm.movaps_rr(d, s);
                            asm.pand(d, V_S1);
                        }
                    }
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
                let (ca, cb, pred_avx, pred_sse) = if break_on_true {
                    match cop {
                        CmpOp::GtS => (r, l, 0x15, 5), // !(l > r)  == !(r < l)  (NLT_UQ / NLT_US)
                        CmpOp::GeS => (r, l, 0x16, 6), // !(l >= r) == !(r <= l) (NLE_UQ / NLE_US)
                        CmpOp::LtS => (l, r, 0x15, 5), // !(l < r)               (NLT_UQ / NLT_US)
                        CmpOp::LeS => (l, r, 0x16, 6), // !(l <= r)              (NLE_UQ / NLE_US)
                        CmpOp::Eq => (l, r, 0x04, 4),  // !(l == r)              (NEQ_UQ)
                        CmpOp::Ne => (l, r, 0x00, 0),  // !(l != r)              (EQ_OQ)
                        _ => unreachable!(),
                    }
                } else {
                    match cop {
                        CmpOp::GtS => (r, l, 0x11, 1), // l > r  == r < l  (LT_OQ / LT_OS)
                        CmpOp::GeS => (r, l, 0x12, 2), // l >= r == r <= l (LE_OQ / LE_OS)
                        CmpOp::LtS => (l, r, 0x11, 1), // l < r            (LT_OQ / LT_OS)
                        CmpOp::LeS => (l, r, 0x12, 2), // l <= r           (LE_OQ / LE_OS)
                        CmpOp::Eq => (l, r, 0x00, 0),  // l == r           (EQ_OQ)
                        CmpOp::Ne => (l, r, 0x04, 4),  // l != r           (NEQ_UQ)
                        _ => unreachable!(),
                    }
                };
                if has_avx512 {
                    asm.vcmpps_k1_k1_z(ca, cb, pred_avx);
                    asm.kortestw_k1_k1();
                    asm.jcc(Cond::E, lbl_inner_done);
                    if delta_after == 1 {
                        asm.vpaddd_zzz_k1(V_IT, V_IT, V_CTRL);
                    } else if delta_after != 0 {
                        bcast_u32(asm, V_S1, delta_after as u32);
                        asm.vpaddd_zzz_k1(V_IT, V_IT, V_S1);
                    }
                } else if has_avx2 {
                    asm.vcmpps_yyyi(V_S1, ca, cb, pred_avx);
                    asm.vpand_yyy(V_CTRL, V_CTRL, V_S1);
                    asm.vptest_yy(V_CTRL, V_CTRL);
                    asm.jcc(Cond::E, lbl_inner_done);
                    if delta_after == 1 {
                        asm.vpsubd_yyy(V_IT, V_IT, V_CTRL);
                    } else if delta_after == -1 {
                        asm.vpaddd_yyy(V_IT, V_IT, V_CTRL);
                    } else if delta_after != 0 {
                        bcast_u32(asm, V_S1, delta_after as u32);
                        asm.vpand_yyy(V_S1, V_S1, V_CTRL);
                        asm.vpaddd_yyy(V_IT, V_IT, V_S1);
                    }
                } else {
                    asm.movaps_rr(V_S1, ca);
                    asm.cmpps(V_S1, cb, pred_sse);
                    asm.pand(V_CTRL, V_S1);
                    asm.movmskps(SCRATCH_GP1, V_CTRL);
                    asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    asm.jcc(Cond::E, lbl_inner_done);
                    if delta_after == 1 {
                        asm.psubd(V_IT, V_CTRL);
                    } else if delta_after == -1 {
                        asm.paddd(V_IT, V_CTRL);
                    } else if delta_after != 0 {
                        bcast_u32(asm, V_S1, delta_after as u32);
                        asm.pand(V_S1, V_CTRL);
                        asm.paddd(V_IT, V_S1);
                    }
                }
            }
        };

        // 3. One-time outer-invariant init steps.
        for &st in &desc.init_steps {
            emit_step(&mut self.asm, st);
        }

        // 4. Outer chunk loop (`W` lanes per trip; tail lanes naturally masked off).
        self.asm.mark_align16(lbl_outer);
        self.asm.bind(lbl_outer);
        self.asm.mov_ri32(Gp::Rdx, lanes);
        self.asm.cmp_ri(false, Gp::Rsi, lanes as i32);
        self.asm.cmovcc(Cond::B, false, Gp::Rdx, Gp::Rsi); // Rdx = chunk_lanes in 1..=W

        // Initialize active mask for `chunk_lanes` and `V_IT`.
        if has_avx512 {
            self.asm.mov_ri32(SCRATCH_GP1, 1);
            self.asm.mov_rr(false, Gp::Rcx, Gp::Rdx);
            self.asm.shl_cl(false, SCRATCH_GP1);
            self.asm.sub_ri(false, SCRATCH_GP1, 1);
            self.asm.kmovw_k1_r32(SCRATCH_GP1);
            self.asm.vpxord_zzz(V_IT, V_IT, V_IT);
            if desc.base_it != 0 {
                bcast_u32(&mut self.asm, V_S1, desc.base_it as u32);
                self.asm.vpaddd_zzz_k1(V_IT, V_IT, V_S1);
            }
        } else if has_avx2 {
            self.asm.vmovd_xr(V_S1, Gp::Rdx);
            self.asm.vpbroadcastd_yx(V_S1, V_S1);
            load_ramp(&mut self.asm, V_S2);
            self.asm.vpcmpgtd_yyy(V_CTRL, V_S1, V_S2);
            self.asm.vpxor_yyy(V_IT, V_IT, V_IT);
            if desc.base_it != 0 {
                bcast_u32(&mut self.asm, V_S1, desc.base_it as u32);
                self.asm.vpand_yyy(V_S1, V_S1, V_CTRL);
                self.asm.vpaddd_yyy(V_IT, V_IT, V_S1);
            }
        } else {
            self.asm.movd_xr(V_S1, Gp::Rdx);
            self.asm.pshufd(V_S1, V_S1, 0x00);
            load_ramp(&mut self.asm, V_S2);
            self.asm.movaps_rr(V_CTRL, V_S1);
            self.asm.pcmpgtd(V_CTRL, V_S2);
            self.asm.pxor(V_IT, V_IT);
            if desc.base_it != 0 {
                bcast_u32(&mut self.asm, V_S1, desc.base_it as u32);
                self.asm.pand(V_S1, V_CTRL);
                self.asm.paddd(V_IT, V_S1);
            }
        }

        // Per-chunk pre-inner steps (e.g. `px -> cx`, `zr = 0`, `zi = 0`).
        for &st in &desc.pre_steps {
            emit_step(&mut self.asm, st);
        }

        // 5. Inner vector loop (`inner_trips` iterations, early-breaks when all lanes inactive).
        self.asm.mov_ri32(Gp::Rcx, desc.inner_trips);
        self.asm.mark_align16(lbl_inner);
        self.asm.bind(lbl_inner);
        for &st in &desc.inner_steps {
            emit_step(&mut self.asm, st);
        }

        // Emit parallel backedge state copies using `V_S1` as cycle breaker.
        let mut pending: Vec<(Xmm, Xmm)> = desc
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
                vmove(&mut self.asm, d, s);
            } else {
                let d0 = pending[0].0;
                vmove(&mut self.asm, V_S1, d0);
                for (_, s) in &mut pending {
                    if *s == d0 {
                        *s = V_S1;
                    }
                }
            }
        }

        self.asm.sub_ri(false, Gp::Rcx, 1);
        self.asm.jcc(Cond::Ne, lbl_inner);

        // 6. Horizontal sum of `V_IT` (`i32` lanes) -> `Rax`.
        self.asm.bind(lbl_inner_done);
        if has_avx512 {
            self.asm.vextracti64x4_yz(V_S1, V_IT, 1);
            self.asm.vpaddd_yyy(V_IT, V_IT, V_S1);
            self.asm.vextracti128_xy(V_S1, V_IT, 1);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x0e);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x01);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vmovd_rx(SCRATCH_GP1, V_IT);
        } else if has_avx2 {
            self.asm.vextracti128_xy(V_S1, V_IT, 1);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x0e);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vpshufd(V_S1, V_IT, 0x01);
            self.asm.vpaddd_xxx(V_IT, V_IT, V_S1);
            self.asm.vmovd_rx(SCRATCH_GP1, V_IT);
        } else {
            self.asm.pshufd(V_S1, V_IT, 0x0e);
            self.asm.paddd(V_IT, V_S1);
            self.asm.pshufd(V_S1, V_IT, 0x01);
            self.asm.paddd(V_IT, V_S1);
            self.asm.movd_rx(SCRATCH_GP1, V_IT);
        }
        self.asm.add_rr(false, Gp::Rax, SCRATCH_GP1);
        self.asm.add_rr(false, Gp::Rdi, Gp::Rdx);
        self.asm.sub_rr(false, Gp::Rsi, Gp::Rdx);
        self.asm.jcc(Cond::Ne, lbl_outer);

        self.asm.bind(lbl_done);
        if has_avx2 {
            self.asm.vzeroupper();
        }
        let d = self.gp_write_reg(res);
        if d != Gp::Rax {
            self.asm.mov_rr(false, d, Gp::Rax);
        }
        self.gp_commit(res, d);
    }

    /// Emits the cold exact-order 128-bit VEX/EVEX fallback for `Op::SlpWideChain` when a
    /// runtime partial overlap between `dst` and a load stream is detected.
    pub(super) fn emit_slp_wide_overlap_fallback(&mut self, desc_idx: u32, args: ValRange) {
        use crate::x64::ir::{WideStep, WideStepOp};
        let desc = self.ir.wide_chains[desc_idx as usize].clone();
        let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
        let dst_val = arg_vals[0];
        let load_vals = &arg_vals[1..1 + desc.n_loads as usize];
        let bcast_vals = &arg_vals[1 + desc.n_loads as usize..];
        let slot_reg = |s: u8| if s == 0 { SCRATCH_FP1 } else { SCRATCH_FP2 };
        let mem_at = |this: &mut Self, addr_v: Val, off: u32| -> Mem {
            if let Loc::Gp(g) = this.loc(addr_v)
                && (this.ir.memory64 || this.is_upper32_zero(addr_v))
            {
                return Mem::indexed(Gp::R14, g, 1, off as i32);
            }
            let ar = this.gp_read(addr_v, SCRATCH_GP1);
            if ar != SCRATCH_GP1 {
                this.asm.mov_rr(this.ir.memory64, SCRATCH_GP1, ar);
            } else if !this.ir.memory64 {
                this.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            }
            Mem::indexed(Gp::R14, SCRATCH_GP1, 1, off as i32)
        };
        for j in 0..u32::from(desc.chunks) {
            let c = if desc.descending {
                u32::from(desc.chunks) - 1 - j
            } else {
                j
            };
            let delta = c * 16;
            for &step in &desc.steps {
                match step {
                    WideStep::Load {
                        dst_slot,
                        load_idx,
                        offset,
                    } => {
                        let m = mem_at(self, load_vals[load_idx as usize], offset + delta);
                        self.asm.vmovdqu_xm(slot_reg(dst_slot), m);
                    }
                    WideStep::Broadcast {
                        dst_slot,
                        bcast_idx,
                    } => {
                        let d = slot_reg(dst_slot);
                        let br = self.fp_read(bcast_vals[bcast_idx as usize], d);
                        if br != d {
                            self.asm.movaps_rr(d, br);
                        }
                    }
                    WideStep::Bin {
                        op,
                        dst_slot,
                        lhs_slot,
                        rhs_slot,
                    } => {
                        let d = slot_reg(dst_slot);
                        let l = slot_reg(lhs_slot);
                        let r = slot_reg(rhs_slot);
                        match op {
                            WideStepOp::F32Add => self.asm.vaddps_xxx(d, l, r),
                            WideStepOp::F32Sub => self.asm.vsubps_xxx(d, l, r),
                            WideStepOp::F32Mul => self.asm.vmulps_xxx(d, l, r),
                            WideStepOp::F32Div => self.asm.vdivps_xxx(d, l, r),
                            WideStepOp::F64Add => self.asm.vaddpd_xxx(d, l, r),
                            WideStepOp::F64Sub => self.asm.vsubpd_xxx(d, l, r),
                            WideStepOp::F64Mul => self.asm.vmulpd_xxx(d, l, r),
                            WideStepOp::F64Div => self.asm.vdivpd_xxx(d, l, r),
                            WideStepOp::I32Add => self.asm.vpaddd_xxx(d, l, r),
                            WideStepOp::I32Sub => self.asm.vpsubd_xxx(d, l, r),
                            WideStepOp::I32Mul => self.asm.vpmulld_xxx(d, l, r),
                            WideStepOp::I64Add => self.asm.vpaddq_xxx(d, l, r),
                            WideStepOp::I64Sub => self.asm.vpsubq_xxx(d, l, r),
                            WideStepOp::VAnd => self.asm.vpand_xxx(d, l, r),
                            WideStepOp::VOr => self.asm.vpor_xxx(d, l, r),
                            WideStepOp::VXor => self.asm.vpxor_xxx(d, l, r),
                            WideStepOp::F32CanonNan => {
                                if self.isa.has_avx512 {
                                    self.asm.vcmpps_k1_evex(0, l, l, 3);
                                    self.asm.vmovaps_k1_evex(0, d, r);
                                } else {
                                    self.asm.vcmpps_xxxi(Xmm::Xmm0, l, l, 0);
                                    self.asm.vblendvps_xxxx(d, r, l, Xmm::Xmm0);
                                }
                            }
                            WideStepOp::F64CanonNan => {
                                if self.isa.has_avx512 {
                                    self.asm.vcmppd_k1_evex(0, l, l, 3);
                                    self.asm.vmovapd_k1_evex(0, d, r);
                                } else {
                                    self.asm.vcmppd_xxxi(Xmm::Xmm0, l, l, 0);
                                    self.asm.vblendvpd_xxxx(d, r, l, Xmm::Xmm0);
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    WideStep::BinMem {
                        op,
                        dst_slot,
                        lhs_slot,
                        load_idx,
                        offset,
                    } => {
                        let d = slot_reg(dst_slot);
                        let l = slot_reg(lhs_slot);
                        let m = mem_at(self, load_vals[load_idx as usize], offset + delta);
                        match op {
                            WideStepOp::F32Add => self.asm.vaddps_xxm(d, l, m),
                            WideStepOp::F32Sub => self.asm.vsubps_xxm(d, l, m),
                            WideStepOp::F32Mul => self.asm.vmulps_xxm(d, l, m),
                            WideStepOp::F32Div => self.asm.vdivps_xxm(d, l, m),
                            WideStepOp::F64Add => self.asm.vaddpd_xxm(d, l, m),
                            WideStepOp::F64Sub => self.asm.vsubpd_xxm(d, l, m),
                            WideStepOp::F64Mul => self.asm.vmulpd_xxm(d, l, m),
                            WideStepOp::F64Div => self.asm.vdivpd_xxm(d, l, m),
                            WideStepOp::I32Add => self.asm.vpaddd_xxm(d, l, m),
                            WideStepOp::I32Sub => self.asm.vpsubd_xxm(d, l, m),
                            WideStepOp::I32Mul => self.asm.vpmulld_xxm(d, l, m),
                            WideStepOp::I64Add => self.asm.vpaddq_xxm(d, l, m),
                            WideStepOp::I64Sub => self.asm.vpsubq_xxm(d, l, m),
                            WideStepOp::VAnd => self.asm.vpand_xxm(d, l, m),
                            WideStepOp::VOr => self.asm.vpor_xxm(d, l, m),
                            WideStepOp::VXor => self.asm.vpxor_xxm(d, l, m),
                            _ => unreachable!(),
                        }
                    }
                    WideStep::TerMem {
                        op,
                        acc_slot,
                        a_slot,
                        load_idx,
                        offset,
                    } => {
                        let acc = slot_reg(acc_slot);
                        let a = slot_reg(a_slot);
                        let m = mem_at(self, load_vals[load_idx as usize], offset + delta);
                        match op {
                            WideStepOp::F32Madd => self.asm.vfmadd231ps_xxm(acc, a, m),
                            WideStepOp::F32Nmadd => self.asm.vfnmadd231ps_xxm(acc, a, m),
                            WideStepOp::F64Madd => self.asm.vfmadd231pd_xxm(acc, a, m),
                            WideStepOp::F64Nmadd => self.asm.vfnmadd231pd_xxm(acc, a, m),
                            _ => unreachable!(),
                        }
                    }
                }
            }
            let m = mem_at(self, dst_val, desc.dst_off + c * 16);
            self.asm.vmovdqu_mx(m, slot_reg(desc.result_slot));
        }
    }

    /// Evaluate both independent halves before writing either result. Xmm14 and
    /// Xmm15 are reserved, including when both inputs live in high EVEX registers.
    pub(super) fn try_fuse_sqrt_pair(
        &mut self,
        first: crate::x64::ir::Inst,
        second: crate::x64::ir::Inst,
    ) -> bool {
        let Some((a, b)) = paired_root_inputs(first, second) else {
            return false;
        };
        if !self.isa.has_avx2 {
            return false;
        }
        let lo = self.fp_read_low16(a, SCRATCH_FP1);
        let hi = self.fp_read_low16(b, SCRATCH_FP2);
        self.asm.vinsertf128_yyx(SCRATCH_FP1, lo, hi, 1);
        self.asm.vsqrtpd_yy(SCRATCH_FP1, SCRATCH_FP1);
        self.asm.vextracti128_xy(SCRATCH_FP2, SCRATCH_FP1, 1);
        self.fp_commit(first.res.unwrap(), SCRATCH_FP1);
        self.fp_commit(second.res.unwrap(), SCRATCH_FP2);
        true
    }
}
