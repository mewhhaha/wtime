//! Pure-AArch64 Ryū 128-bit shortest round-trip `f64`/`f32` formatter
//! (`HELPER_GOOSE_FMT_FLOAT`).

use crate::x64::standalone_rt::build_ryu_pow5_tables;

use super::super::asm::{A64Asm, A64RelocTarget, Cond, Reg, VReg};
use super::emit_fmt_u64_to_buf;

/// Emits `HELPER_GOOSE_FMT_FLOAT` on AArch64: exact Ryū 128-bit shortest round-trip `f64`/`f32`
/// formatter with Goose's exact layout (`nan`, `inf`, `-inf`, `0.0`, `-0.0`, fixed vs scientific).
///
/// ABI:
/// - Input: `X0 = out_ptr (char[32])`, `V0 = value`, `W1 = is_f64 (1 = f64, 0 = f32)`
/// - Output: `X0 = byte_len (1..=32)` written to `[out_ptr..out_ptr + X0]`
/// - Preserves `X19..X28, FP, LR, V8..V15`.
pub fn emit_a64_helper_goose_fmt_float() -> Result<A64Asm, String> {
    let mut a = A64Asm::new();
    let (inv_bytes, pow_bytes) = build_ryu_pow5_tables();
    let inv_tbl_off = a.add_local_rodata(16, &inv_bytes);
    let pow_tbl_off = a.add_local_rodata(16, &pow_bytes);

    // 192-byte frame: [SP+0..128] locals/buffers, [SP+128..192] saved X19..X24, FP, LR.
    a.sub_imm(true, Reg::SP, Reg::SP, 192);
    a.stp_x(Reg::X19, Reg::X20, Reg::SP, 128);
    a.stp_x(Reg::X21, Reg::X22, Reg::SP, 144);
    a.stp_x(Reg::X23, Reg::X24, Reg::SP, 160);
    a.stp_x(Reg::FP, Reg::LR, Reg::SP, 176);
    a.str_uimm(true, Reg::X0, Reg::SP, 0); // [SP+0] = out_ptr
    a.uxtw(Reg::X2, Reg::X1);
    a.str_uimm(true, Reg::X2, Reg::SP, 120); // [SP+120] = mode (0=f32, 1=f64, 2=f64_digits)

    // Unpack: sign -> [SP+8], exp -> X9, mant -> X10, exp_max -> X11, bias_adj -> X12, imp_bit -> X13
    let lbl_f32 = a.new_label();
    let lbl_unpacked = a.new_label();
    a.cbz(false, Reg::X1, lbl_f32);
    // f64 unpack
    a.fmov_gp_from_fp(true, Reg::X2, VReg::V0);
    a.lsr_imm(true, Reg::X3, Reg::X2, 63);
    a.str_uimm(true, Reg::X3, Reg::SP, 8);
    a.lsr_imm(true, Reg::X9, Reg::X2, 52);
    a.mov_imm32(Reg::X11, 0x7ff);
    a.and_r(true, Reg::X9, Reg::X9, Reg::X11);
    a.mov_imm64(Reg::X13, (1u64 << 52) - 1);
    a.and_r(true, Reg::X10, Reg::X2, Reg::X13);
    a.mov_imm32(Reg::X12, 1077); // 1023 + 52 + 2
    a.mov_imm64(Reg::X13, 1u64 << 52);
    a.b(lbl_unpacked);

    // f32 unpack
    a.bind(lbl_f32);
    a.fmov_gp_from_fp(false, Reg::X2, VReg::V0);
    a.lsr_imm(false, Reg::X3, Reg::X2, 31);
    a.str_uimm(true, Reg::X3, Reg::SP, 8);
    a.lsr_imm(false, Reg::X9, Reg::X2, 23);
    a.mov_imm32(Reg::X11, 0xff);
    a.and_r(false, Reg::X9, Reg::X9, Reg::X11);
    a.mov_imm32(Reg::X13, 0x7f_ffff);
    a.and_r(false, Reg::X10, Reg::X2, Reg::X13);
    a.mov_imm32(Reg::X12, 152); // 127 + 23 + 2
    a.mov_imm64(Reg::X13, 1u64 << 23);

    a.bind(lbl_unpacked);
    let lbl_ret = a.new_label();
    let lbl_not_max = a.new_label();
    let lbl_not_zero = a.new_label();

    // Check exp == exp_max (NaN or ±inf)
    a.cmp_r(true, Reg::X9, Reg::X11);
    a.b_cond(Cond::Ne, lbl_not_max);
    let lbl_special_zero_ret = a.new_label();
    a.ldr_uimm(true, Reg::X3, Reg::SP, 120);
    a.cmp_imm(true, Reg::X3, 2);
    a.b_cond(Cond::Eq, lbl_special_zero_ret);
    let lbl_inf = a.new_label();
    a.cbz(true, Reg::X10, lbl_inf);
    // "nan"
    a.mov_imm32(Reg::X3, u32::from(b'n'));
    a.strb_uimm(Reg::X3, Reg::X0, 0);
    a.mov_imm32(Reg::X3, u32::from(b'a'));
    a.strb_uimm(Reg::X3, Reg::X0, 1);
    a.mov_imm32(Reg::X3, u32::from(b'n'));
    a.strb_uimm(Reg::X3, Reg::X0, 2);
    a.mov_imm32(Reg::X0, 3);
    a.b(lbl_ret);

    a.bind(lbl_inf);
    let lbl_pos_inf = a.new_label();
    a.ldr_uimm(true, Reg::X3, Reg::SP, 8);
    a.cbz(true, Reg::X3, lbl_pos_inf);
    for (i, &ch) in b"-inf".iter().enumerate() {
        a.mov_imm32(Reg::X3, u32::from(ch));
        a.strb_uimm(Reg::X3, Reg::X0, i as u32);
    }
    a.mov_imm32(Reg::X0, 4);
    a.b(lbl_ret);
    a.bind(lbl_pos_inf);
    for (i, &ch) in b"inf".iter().enumerate() {
        a.mov_imm32(Reg::X3, u32::from(ch));
        a.strb_uimm(Reg::X3, Reg::X0, i as u32);
    }
    a.mov_imm32(Reg::X0, 3);
    a.b(lbl_ret);

    // Check ±0.0
    a.bind(lbl_not_max);
    a.orr_r(true, Reg::X2, Reg::X9, Reg::X10);
    a.cbnz(true, Reg::X2, lbl_not_zero);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 120);
    a.cmp_imm(true, Reg::X3, 2);
    a.b_cond(Cond::Eq, lbl_special_zero_ret);
    let lbl_pos_zero = a.new_label();
    a.ldr_uimm(true, Reg::X3, Reg::SP, 8);
    a.cbz(true, Reg::X3, lbl_pos_zero);
    for (i, &ch) in b"-0.0".iter().enumerate() {
        a.mov_imm32(Reg::X3, u32::from(ch));
        a.strb_uimm(Reg::X3, Reg::X0, i as u32);
    }
    a.mov_imm32(Reg::X0, 4);
    a.b(lbl_ret);
    a.bind(lbl_pos_zero);
    for (i, &ch) in b"0.0".iter().enumerate() {
        a.mov_imm32(Reg::X3, u32::from(ch));
        a.strb_uimm(Reg::X3, Reg::X0, i as u32);
    }
    a.mov_imm32(Reg::X0, 3);
    a.b(lbl_ret);
    a.bind(lbl_special_zero_ret);
    a.movz(true, Reg::X0, 0, 0);
    a.b(lbl_ret);

    // Finite non-zero: X2 = m2, X19 = e2 (signed i64), X20 = flags
    a.bind(lbl_not_zero);
    let lbl_subnorm = a.new_label();
    let lbl_got_m2 = a.new_label();
    a.cbz(true, Reg::X9, lbl_subnorm);
    // Normal: m2 = mant | imp_bit, e2 = exp - bias_adj, mm_shift = (mant != 0 || exp <= 1)
    a.orr_r(true, Reg::X2, Reg::X10, Reg::X13);
    a.sub_r(true, Reg::X19, Reg::X9, Reg::X12);
    a.movz(true, Reg::X20, 0, 0);
    let lbl_mm1 = a.new_label();
    a.cbnz(true, Reg::X10, lbl_mm1);
    a.cmp_imm(true, Reg::X9, 1);
    a.b_cond(Cond::Gt, lbl_got_m2);
    a.bind(lbl_mm1);
    a.mov_imm32(Reg::X20, 8); // bit 3 = mm_shift = 1
    a.b(lbl_got_m2);

    a.bind(lbl_subnorm);
    a.mov_r(true, Reg::X2, Reg::X10);
    a.mov_imm32(Reg::X3, 1);
    a.sub_r(true, Reg::X19, Reg::X3, Reg::X12);
    a.mov_imm32(Reg::X20, 8);

    a.bind(lbl_got_m2);
    // accept_bounds = ((m2 & 1) == 0) -> bit 0 of X20
    a.mov_imm32(Reg::X3, 1);
    a.and_r(true, Reg::X4, Reg::X2, Reg::X3);
    let lbl_odd = a.new_label();
    a.cbnz(true, Reg::X4, lbl_odd);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3);
    a.bind(lbl_odd);

    // mv = 4*m2, mp = mv + 2, mm = mv - 1 - mm_shift
    a.lsl_imm(true, Reg::X2, Reg::X2, 2);
    a.str_uimm(true, Reg::X2, Reg::SP, 16);
    a.add_imm(true, Reg::X3, Reg::X2, 2);
    a.str_uimm(true, Reg::X3, Reg::SP, 24);
    a.sub_imm(true, Reg::X2, Reg::X2, 1);
    a.mov_imm32(Reg::X3, 8);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    let lbl_no_mm = a.new_label();
    a.cbz(true, Reg::X4, lbl_no_mm);
    a.sub_imm(true, Reg::X2, Reg::X2, 1);
    a.bind(lbl_no_mm);
    a.str_uimm(true, Reg::X2, Reg::SP, 32);
    a.str_uimm(true, Reg::X20, Reg::SP, 48);

    // Inline 128-bit mulShift64 over [SP+16], [SP+24], [SP+32]:
    // Inputs: X21 = mul_lo, X22 = mul_hi, X23 = shift - 64.
    let emit_mul_shift_all3 = |a: &mut A64Asm| {
        a.mov_imm32(Reg::X24, 64);
        a.sub_r(true, Reg::X24, Reg::X24, Reg::X23); // X24 = 64 - (shift - 64)
        for slot in [16u32, 24, 32] {
            a.ldr_uimm(true, Reg::X0, Reg::SP, slot);
            a.umulh(Reg::X1, Reg::X0, Reg::X21);
            a.mul(true, Reg::X2, Reg::X0, Reg::X22);
            a.umulh(Reg::X3, Reg::X0, Reg::X22);
            a.adds_r(true, Reg::X2, Reg::X2, Reg::X1);
            a.adc(true, Reg::X3, Reg::X3, Reg::XZR);
            a.lsrv(true, Reg::X2, Reg::X2, Reg::X23);
            a.lslv(true, Reg::X3, Reg::X3, Reg::X24);
            a.cmp_imm(true, Reg::X23, 0);
            a.csel(true, Reg::X3, Reg::XZR, Reg::X3, Cond::Eq);
            a.orr_r(true, Reg::X0, Reg::X2, Reg::X3);
            a.str_uimm(true, Reg::X0, Reg::SP, slot);
        }
    };

    // Inline divisibility check: `5^q | X0` (q in X21); returns X0 = 1 iff divisible.
    let emit_div_pow5 = |a: &mut A64Asm| {
        let lp = a.new_label();
        let no = a.new_label();
        let yes = a.new_label();
        let end = a.new_label();
        a.mov_r(true, Reg::X1, Reg::X21);
        a.mov_imm32(Reg::X2, 5);
        a.bind(lp);
        a.cbz(true, Reg::X1, yes);
        a.udiv(true, Reg::X3, Reg::X0, Reg::X2);
        a.msub(true, Reg::X4, Reg::X3, Reg::X2, Reg::X0);
        a.cbnz(true, Reg::X4, no);
        a.mov_r(true, Reg::X0, Reg::X3);
        a.sub_imm(true, Reg::X1, Reg::X1, 1);
        a.b(lp);
        a.bind(yes);
        a.mov_imm32(Reg::X0, 1);
        a.b(end);
        a.bind(no);
        a.movz(true, Reg::X0, 0, 0);
        a.bind(end);
    };

    let lbl_e2_neg = a.new_label();
    let lbl_after_mul = a.new_label();
    a.cmp_imm(true, Reg::X19, 0);
    a.b_cond(Cond::Lt, lbl_e2_neg);

    // ---- Case e2 >= 0 ----
    // q = (e2 * 78913) >> 18; if e2 > 3 && q > 0 { q -= 1 }
    a.mov_imm64(Reg::X3, 78_913);
    a.mul(true, Reg::X21, Reg::X19, Reg::X3);
    a.lsr_imm(true, Reg::X21, Reg::X21, 18);
    let lbl_no_dec_q1 = a.new_label();
    a.cmp_imm(true, Reg::X19, 3);
    a.b_cond(Cond::Le, lbl_no_dec_q1);
    a.cbz(true, Reg::X21, lbl_no_dec_q1);
    a.sub_imm(true, Reg::X21, Reg::X21, 1);
    a.bind(lbl_no_dec_q1);
    a.str_uimm(true, Reg::X21, Reg::SP, 40); // e10 = q

    // pow5bits(q) -> X3
    let lbl_p5b1_z = a.new_label();
    let lbl_p5b1_done = a.new_label();
    a.cbz(true, Reg::X21, lbl_p5b1_z);
    a.mov_imm64(Reg::X4, 1_217_359);
    a.mul(true, Reg::X3, Reg::X21, Reg::X4);
    a.lsr_imm(true, Reg::X3, Reg::X3, 19);
    a.add_imm(true, Reg::X3, Reg::X3, 1);
    a.b(lbl_p5b1_done);
    a.bind(lbl_p5b1_z);
    a.mov_imm32(Reg::X3, 1);
    a.bind(lbl_p5b1_done);
    // shift - 64 = q + p5b + 60 - e2
    a.add_r(true, Reg::X3, Reg::X3, Reg::X21);
    a.add_imm(true, Reg::X3, Reg::X3, 60);
    a.sub_r(true, Reg::X3, Reg::X3, Reg::X19);
    a.str_uimm(true, Reg::X3, Reg::SP, 56);

    // Trailing-zero check when q <= 21
    let lbl_pos_skip_tz = a.new_label();
    let lbl_pos_q_nz = a.new_label();
    a.cmp_imm(true, Reg::X21, 21);
    a.b_cond(Cond::Gt, lbl_pos_skip_tz);
    a.cbnz(true, Reg::X21, lbl_pos_q_nz);
    // q == 0
    a.mov_imm32(Reg::X3, 2);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vr_tz
    a.mov_imm32(Reg::X3, 1);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    let lbl_pos_q0_no_ab = a.new_label();
    a.cbz(true, Reg::X4, lbl_pos_q0_no_ab);
    a.mov_imm32(Reg::X3, 4);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vm_tz
    a.b(lbl_pos_skip_tz);
    a.bind(lbl_pos_q0_no_ab);
    a.mov_imm32(Reg::X3, 16);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // dec_vp
    a.b(lbl_pos_skip_tz);

    a.bind(lbl_pos_q_nz);
    a.ldr_uimm(true, Reg::X0, Reg::SP, 16); // mv
    a.mov_imm32(Reg::X2, 5);
    a.udiv(true, Reg::X3, Reg::X0, Reg::X2);
    a.msub(true, Reg::X4, Reg::X3, Reg::X2, Reg::X0);
    let lbl_mv_not5 = a.new_label();
    a.cbnz(true, Reg::X4, lbl_mv_not5);
    emit_div_pow5(&mut a);
    a.cbz(false, Reg::X0, lbl_pos_skip_tz);
    a.mov_imm32(Reg::X3, 2);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vr_tz
    a.b(lbl_pos_skip_tz);

    a.bind(lbl_mv_not5);
    let lbl_pos_no_ab = a.new_label();
    a.mov_imm32(Reg::X3, 1);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_pos_no_ab);
    a.ldr_uimm(true, Reg::X0, Reg::SP, 32); // mm
    emit_div_pow5(&mut a);
    a.cbz(false, Reg::X0, lbl_pos_skip_tz);
    a.mov_imm32(Reg::X3, 4);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vm_tz
    a.b(lbl_pos_skip_tz);

    a.bind(lbl_pos_no_ab);
    a.ldr_uimm(true, Reg::X0, Reg::SP, 24); // mp
    emit_div_pow5(&mut a);
    a.cbz(false, Reg::X0, lbl_pos_skip_tz);
    a.mov_imm32(Reg::X3, 16);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // dec_vp

    a.bind(lbl_pos_skip_tz);
    a.str_uimm(true, Reg::X20, Reg::SP, 48);
    // Load POW5_INV_SPLIT[q] into (X21, X22)
    a.adr_reloc(Reg::X5, A64RelocTarget::LocalRodata(inv_tbl_off));
    a.lsl_imm(true, Reg::X6, Reg::X21, 4);
    a.add_r(true, Reg::X5, Reg::X5, Reg::X6);
    a.ldr_uimm(true, Reg::X21, Reg::X5, 0);
    a.ldr_uimm(true, Reg::X22, Reg::X5, 8);
    a.ldr_uimm(true, Reg::X23, Reg::SP, 56);
    emit_mul_shift_all3(&mut a);
    a.b(lbl_after_mul);

    // ---- Case e2 < 0 ----
    a.bind(lbl_e2_neg);
    a.neg_r(true, Reg::X19, Reg::X19); // X19 = -e2 > 0
    a.mov_imm64(Reg::X3, 732_923);
    a.mul(true, Reg::X21, Reg::X19, Reg::X3);
    a.lsr_imm(true, Reg::X21, Reg::X21, 20);
    let lbl_no_dec_q2 = a.new_label();
    a.cmp_imm(true, Reg::X19, 1);
    a.b_cond(Cond::Le, lbl_no_dec_q2);
    a.cbz(true, Reg::X21, lbl_no_dec_q2);
    a.sub_imm(true, Reg::X21, Reg::X21, 1);
    a.bind(lbl_no_dec_q2);
    // e10 = q - (-e2)
    a.sub_r(true, Reg::X3, Reg::X21, Reg::X19);
    a.str_uimm(true, Reg::X3, Reg::SP, 40);
    // idx = (-e2) - q -> X22
    a.sub_r(true, Reg::X22, Reg::X19, Reg::X21);

    // pow5bits(idx) -> X3
    let lbl_p5b2_z = a.new_label();
    let lbl_p5b2_done = a.new_label();
    a.cbz(true, Reg::X22, lbl_p5b2_z);
    a.mov_imm64(Reg::X4, 1_217_359);
    a.mul(true, Reg::X3, Reg::X22, Reg::X4);
    a.lsr_imm(true, Reg::X3, Reg::X3, 19);
    a.add_imm(true, Reg::X3, Reg::X3, 1);
    a.b(lbl_p5b2_done);
    a.bind(lbl_p5b2_z);
    a.mov_imm32(Reg::X3, 1);
    a.bind(lbl_p5b2_done);
    // shift - 64 = q + 61 - p5b
    a.add_imm(true, Reg::X4, Reg::X21, 61);
    a.sub_r(true, Reg::X4, Reg::X4, Reg::X3);
    a.str_uimm(true, Reg::X4, Reg::SP, 56);

    // Trailing-zero check on mv
    let lbl_neg_q_gt1 = a.new_label();
    let lbl_neg_tz_done = a.new_label();
    a.cmp_imm(true, Reg::X21, 1);
    a.b_cond(Cond::Gt, lbl_neg_q_gt1);
    a.mov_imm32(Reg::X3, 2);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vr_tz
    let lbl_neg_no_ab = a.new_label();
    a.mov_imm32(Reg::X3, 1);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_neg_no_ab);
    let lbl_neg_set_vm = a.new_label();
    a.cbz(true, Reg::X21, lbl_neg_set_vm);
    a.mov_imm32(Reg::X3, 8);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_neg_tz_done);
    a.bind(lbl_neg_set_vm);
    a.mov_imm32(Reg::X3, 4);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vm_tz
    a.b(lbl_neg_tz_done);
    a.bind(lbl_neg_no_ab);
    a.mov_imm32(Reg::X3, 16);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // dec_vp
    a.b(lbl_neg_tz_done);

    a.bind(lbl_neg_q_gt1);
    a.cmp_imm(true, Reg::X21, 63);
    a.b_cond(Cond::Ge, lbl_neg_tz_done);
    a.mov_imm32(Reg::X3, 1);
    a.lslv(true, Reg::X3, Reg::X3, Reg::X21);
    a.sub_imm(true, Reg::X3, Reg::X3, 1);
    a.ldr_uimm(true, Reg::X4, Reg::SP, 16);
    a.and_r(true, Reg::X3, Reg::X3, Reg::X4);
    a.cbnz(true, Reg::X3, lbl_neg_tz_done);
    a.mov_imm32(Reg::X3, 2);
    a.orr_r(true, Reg::X20, Reg::X20, Reg::X3); // vr_tz

    a.bind(lbl_neg_tz_done);
    a.str_uimm(true, Reg::X20, Reg::SP, 48);
    // Load POW5_SPLIT[idx] into (X21, X22)
    a.adr_reloc(Reg::X5, A64RelocTarget::LocalRodata(pow_tbl_off));
    a.lsl_imm(true, Reg::X6, Reg::X22, 4);
    a.add_r(true, Reg::X5, Reg::X5, Reg::X6);
    a.ldr_uimm(true, Reg::X21, Reg::X5, 0);
    a.ldr_uimm(true, Reg::X22, Reg::X5, 8);
    a.ldr_uimm(true, Reg::X23, Reg::SP, 56);
    emit_mul_shift_all3(&mut a);

    // ---- Common post-mul digit reduction ----
    // X20 = flags, X21 = vr, X22 = vp, X23 = vm, X19 = removed, X24 = last_removed, X15 = 10
    a.bind(lbl_after_mul);
    a.ldr_uimm(true, Reg::X20, Reg::SP, 48);
    a.ldr_uimm(true, Reg::X21, Reg::SP, 16); // vr
    a.ldr_uimm(true, Reg::X22, Reg::SP, 24); // vp
    a.ldr_uimm(true, Reg::X23, Reg::SP, 32); // vm
    let lbl_no_dec_vp = a.new_label();
    a.mov_imm32(Reg::X3, 16);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_no_dec_vp);
    a.sub_imm(true, Reg::X22, Reg::X22, 1);
    a.bind(lbl_no_dec_vp);

    a.movz(true, Reg::X19, 0, 0); // removed = 0
    a.movz(true, Reg::X24, 0, 0); // last_removed = 0
    a.mov_imm32(Reg::X15, 10);

    let lbl_fast_red = a.new_label();
    let lbl_got_output = a.new_label();
    a.mov_imm32(Reg::X3, 6);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_fast_red);

    // Slow/exact trailing-zero reduction loop
    let lbl_tz_lp = a.new_label();
    let lbl_tz_lp_done = a.new_label();
    a.bind(lbl_tz_lp);
    a.udiv(true, Reg::X0, Reg::X22, Reg::X15); // X0 = vp / 10
    a.udiv(true, Reg::X1, Reg::X23, Reg::X15); // X1 = vm / 10
    a.msub(true, Reg::X2, Reg::X1, Reg::X15, Reg::X23); // X2 = vm % 10
    a.cmp_r(true, Reg::X0, Reg::X1);
    a.b_cond(Cond::Ls, lbl_tz_lp_done);
    let lbl_tz_k1 = a.new_label();
    a.cbz(true, Reg::X2, lbl_tz_k1);
    a.mov_imm64(Reg::X3, !4u64);
    a.and_r(true, Reg::X20, Reg::X20, Reg::X3);
    a.bind(lbl_tz_k1);
    let lbl_tz_k2 = a.new_label();
    a.cbz(true, Reg::X24, lbl_tz_k2);
    a.mov_imm64(Reg::X3, !2u64);
    a.and_r(true, Reg::X20, Reg::X20, Reg::X3);
    a.bind(lbl_tz_k2);
    a.udiv(true, Reg::X3, Reg::X21, Reg::X15);
    a.msub(true, Reg::X24, Reg::X3, Reg::X15, Reg::X21);
    a.mov_r(true, Reg::X21, Reg::X3);
    a.mov_r(true, Reg::X22, Reg::X0);
    a.mov_r(true, Reg::X23, Reg::X1);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.b(lbl_tz_lp);

    a.bind(lbl_tz_lp_done);
    let lbl_vm_tz_done = a.new_label();
    a.mov_imm32(Reg::X3, 4);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_vm_tz_done);
    let lbl_vm_lp = a.new_label();
    a.bind(lbl_vm_lp);
    a.cbz(true, Reg::X23, lbl_vm_tz_done);
    a.udiv(true, Reg::X1, Reg::X23, Reg::X15);
    a.msub(true, Reg::X2, Reg::X1, Reg::X15, Reg::X23);
    a.cbnz(true, Reg::X2, lbl_vm_tz_done);
    a.mov_r(true, Reg::X23, Reg::X1);
    let lbl_vm_k = a.new_label();
    a.cbz(true, Reg::X24, lbl_vm_k);
    a.mov_imm64(Reg::X3, !2u64);
    a.and_r(true, Reg::X20, Reg::X20, Reg::X3);
    a.bind(lbl_vm_k);
    a.udiv(true, Reg::X3, Reg::X21, Reg::X15);
    a.msub(true, Reg::X24, Reg::X3, Reg::X15, Reg::X21);
    a.mov_r(true, Reg::X21, Reg::X3);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.b(lbl_vm_lp);

    a.bind(lbl_vm_tz_done);
    let lbl_no_tie = a.new_label();
    a.mov_imm32(Reg::X3, 2);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cbz(true, Reg::X4, lbl_no_tie);
    a.cmp_imm(true, Reg::X24, 5);
    a.b_cond(Cond::Ne, lbl_no_tie);
    a.mov_imm32(Reg::X3, 1);
    a.and_r(true, Reg::X4, Reg::X21, Reg::X3);
    a.cbnz(true, Reg::X4, lbl_no_tie);
    a.mov_imm32(Reg::X24, 4);
    a.bind(lbl_no_tie);

    a.mov_r(true, Reg::X0, Reg::X21);
    let lbl_tz_inc = a.new_label();
    a.cmp_imm(true, Reg::X24, 5);
    a.b_cond(Cond::Hs, lbl_tz_inc);
    a.cmp_r(true, Reg::X21, Reg::X23);
    a.b_cond(Cond::Ne, lbl_got_output);
    a.mov_imm32(Reg::X3, 5);
    a.and_r(true, Reg::X4, Reg::X20, Reg::X3);
    a.cmp_imm(true, Reg::X4, 5);
    a.b_cond(Cond::Eq, lbl_got_output);
    a.bind(lbl_tz_inc);
    a.add_imm(true, Reg::X0, Reg::X0, 1);
    a.b(lbl_got_output);

    // Fast reduction loop (!vr_tz && !vm_tz)
    a.bind(lbl_fast_red);
    let lbl_f_lp = a.new_label();
    let lbl_f_done = a.new_label();
    a.bind(lbl_f_lp);
    a.udiv(true, Reg::X0, Reg::X22, Reg::X15);
    a.udiv(true, Reg::X1, Reg::X23, Reg::X15);
    a.cmp_r(true, Reg::X0, Reg::X1);
    a.b_cond(Cond::Ls, lbl_f_done);
    a.udiv(true, Reg::X3, Reg::X21, Reg::X15);
    a.msub(true, Reg::X24, Reg::X3, Reg::X15, Reg::X21);
    a.mov_r(true, Reg::X21, Reg::X3);
    a.mov_r(true, Reg::X22, Reg::X0);
    a.mov_r(true, Reg::X23, Reg::X1);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.b(lbl_f_lp);
    a.bind(lbl_f_done);
    a.mov_r(true, Reg::X0, Reg::X21);
    let lbl_f_inc = a.new_label();
    a.cmp_imm(true, Reg::X24, 5);
    a.b_cond(Cond::Hs, lbl_f_inc);
    a.cmp_r(true, Reg::X21, Reg::X23);
    a.b_cond(Cond::Ne, lbl_got_output);
    a.bind(lbl_f_inc);
    a.add_imm(true, Reg::X0, Reg::X0, 1);

    // ---- Format `output` (X0) + Goose layout ----
    a.bind(lbl_got_output);
    a.ldr_uimm(true, Reg::X20, Reg::SP, 40); // e10
    a.add_r(true, Reg::X20, Reg::X20, Reg::X19); // exp10 = e10 + removed
    emit_fmt_u64_to_buf(&mut a, Reg::X0, 96); // X4 = digits ptr, X5 = orig_len
    // first_exp = exp10 + orig_len - 1 -> X20
    a.add_r(true, Reg::X20, Reg::X20, Reg::X5);
    a.sub_imm(true, Reg::X20, Reg::X20, 1);
    // Trim trailing '0's (count -> X21, digits ptr -> X22)
    a.mov_r(true, Reg::X21, Reg::X5);
    a.mov_r(true, Reg::X22, Reg::X4);
    let lbl_trim = a.new_label();
    let lbl_trim_done = a.new_label();
    a.bind(lbl_trim);
    a.cmp_imm(true, Reg::X21, 1);
    a.b_cond(Cond::Le, lbl_trim_done);
    a.sub_imm(true, Reg::X3, Reg::X21, 1);
    a.ldrb_reg(Reg::X2, Reg::X22, Reg::X3, false);
    a.cmp_imm(false, Reg::X2, u16::from(b'0'));
    a.b_cond(Cond::Ne, lbl_trim_done);
    a.mov_r(true, Reg::X21, Reg::X3);
    a.b(lbl_trim);
    a.bind(lbl_trim_done);

    // Mode 2 (`gs_f64_digits`): copy trimmed digits to `[out_ptr..+count]`, store `point = first_exp + 1` at `[out_ptr + 24]`, return `count`.
    let lbl_not_digits_mode = a.new_label();
    a.ldr_uimm(true, Reg::X3, Reg::SP, 120);
    a.cmp_imm(true, Reg::X3, 2);
    a.b_cond(Cond::Ne, lbl_not_digits_mode);
    a.ldr_uimm(true, Reg::X0, Reg::SP, 0);
    a.add_imm(true, Reg::X3, Reg::X20, 1);
    a.str_uimm(true, Reg::X3, Reg::X0, 24);
    a.movz(true, Reg::X4, 0, 0);
    let lbl_dcp = a.new_label();
    let lbl_dcp_done = a.new_label();
    a.bind(lbl_dcp);
    a.cmp_r(true, Reg::X4, Reg::X21);
    a.b_cond(Cond::Hs, lbl_dcp_done);
    a.ldrb_reg(Reg::X5, Reg::X22, Reg::X4, false);
    a.strb_reg(Reg::X5, Reg::X0, Reg::X4, false);
    a.add_imm(true, Reg::X4, Reg::X4, 1);
    a.b(lbl_dcp);
    a.bind(lbl_dcp_done);
    a.mov_r(true, Reg::X0, Reg::X21);
    a.b(lbl_ret);
    a.bind(lbl_not_digits_mode);

    // Goose writer: X19 = out_cur, X23 = orig_out_ptr, X22 = digits, X21 = count, X20 = first_exp
    a.ldr_uimm(true, Reg::X19, Reg::SP, 0);
    a.mov_r(true, Reg::X23, Reg::X19);
    let lbl_no_minus = a.new_label();
    a.ldr_uimm(true, Reg::X3, Reg::SP, 8);
    a.cbz(true, Reg::X3, lbl_no_minus);
    a.mov_imm32(Reg::X3, u32::from(b'-'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.bind(lbl_no_minus);

    let emit_copy_n = |a: &mut A64Asm, src: Reg, cnt: Reg| {
        let lp = a.new_label();
        let dn = a.new_label();
        a.bind(lp);
        a.cmp_imm(true, cnt, 0);
        a.b_cond(Cond::Le, dn);
        a.ldrb_uimm(Reg::X3, src, 0);
        a.strb_uimm(Reg::X3, Reg::X19, 0);
        a.add_imm(true, src, src, 1);
        a.add_imm(true, Reg::X19, Reg::X19, 1);
        a.sub_imm(true, cnt, cnt, 1);
        a.b(lp);
        a.bind(dn);
    };
    let emit_zeros_n = |a: &mut A64Asm, cnt: Reg| {
        let lp = a.new_label();
        let dn = a.new_label();
        a.mov_imm32(Reg::X3, u32::from(b'0'));
        a.bind(lp);
        a.cmp_imm(true, cnt, 0);
        a.b_cond(Cond::Le, dn);
        a.strb_uimm(Reg::X3, Reg::X19, 0);
        a.add_imm(true, Reg::X19, Reg::X19, 1);
        a.sub_imm(true, cnt, cnt, 1);
        a.b(lp);
        a.bind(dn);
    };

    // max_exp = max(count, 15) -> X24
    a.mov_imm32(Reg::X24, 15);
    a.cmp_r(true, Reg::X21, Reg::X24);
    a.csel(true, Reg::X24, Reg::X21, Reg::X24, Cond::Gt);

    let lbl_sci = a.new_label();
    let lbl_not_sci = a.new_label();
    let lbl_layout_done = a.new_label();
    a.mov_imm64(Reg::X3, (-4i64) as u64);
    a.cmp_r(true, Reg::X20, Reg::X3);
    a.b_cond(Cond::Lt, lbl_sci);
    a.cmp_r(true, Reg::X20, Reg::X24);
    a.b_cond(Cond::Lt, lbl_not_sci);

    // Scientific: d[.ddd]e[+-]dd[d]
    a.bind(lbl_sci);
    a.ldrb_uimm(Reg::X3, Reg::X22, 0);
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X22, Reg::X22, 1);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.sub_imm(true, Reg::X21, Reg::X21, 1);
    let lbl_sci_e = a.new_label();
    a.cmp_imm(true, Reg::X21, 0);
    a.b_cond(Cond::Le, lbl_sci_e);
    a.mov_imm32(Reg::X3, u32::from(b'.'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    emit_copy_n(&mut a, Reg::X22, Reg::X21);
    a.bind(lbl_sci_e);
    a.mov_imm32(Reg::X3, u32::from(b'e'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    let lbl_epos = a.new_label();
    let lbl_edig = a.new_label();
    a.cmp_imm(true, Reg::X20, 0);
    a.b_cond(Cond::Ge, lbl_epos);
    a.mov_imm32(Reg::X3, u32::from(b'-'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.neg_r(true, Reg::X20, Reg::X20);
    a.b(lbl_edig);
    a.bind(lbl_epos);
    a.mov_imm32(Reg::X3, u32::from(b'+'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.bind(lbl_edig);
    let lbl_e_ge10 = a.new_label();
    a.cmp_imm(true, Reg::X20, 10);
    a.b_cond(Cond::Hs, lbl_e_ge10);
    a.mov_imm32(Reg::X3, u32::from(b'0'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(false, Reg::X20, Reg::X20, u16::from(b'0'));
    a.strb_uimm(Reg::X20, Reg::X19, 1);
    a.add_imm(true, Reg::X19, Reg::X19, 2);
    a.b(lbl_layout_done);
    a.bind(lbl_e_ge10);
    emit_fmt_u64_to_buf(&mut a, Reg::X20, 112); // X4 = ptr, X5 = len
    emit_copy_n(&mut a, Reg::X4, Reg::X5);
    a.b(lbl_layout_done);

    // Fixed layouts
    a.bind(lbl_not_sci);
    let lbl_ge0 = a.new_label();
    a.cmp_imm(true, Reg::X20, 0);
    a.b_cond(Cond::Ge, lbl_ge0);
    a.mov_imm32(Reg::X3, u32::from(b'0'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.mov_imm32(Reg::X3, u32::from(b'.'));
    a.strb_uimm(Reg::X3, Reg::X19, 1);
    a.add_imm(true, Reg::X19, Reg::X19, 2);
    a.neg_r(true, Reg::X20, Reg::X20);
    a.sub_imm(true, Reg::X20, Reg::X20, 1);
    emit_zeros_n(&mut a, Reg::X20);
    emit_copy_n(&mut a, Reg::X22, Reg::X21);
    a.b(lbl_layout_done);

    a.bind(lbl_ge0);
    a.add_imm(true, Reg::X20, Reg::X20, 1); // whole = first_exp + 1
    let lbl_split = a.new_label();
    a.cmp_r(true, Reg::X21, Reg::X20);
    a.b_cond(Cond::Gt, lbl_split);
    a.sub_r(true, Reg::X20, Reg::X20, Reg::X21);
    emit_copy_n(&mut a, Reg::X22, Reg::X21);
    emit_zeros_n(&mut a, Reg::X20);
    a.mov_imm32(Reg::X3, u32::from(b'.'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.mov_imm32(Reg::X3, u32::from(b'0'));
    a.strb_uimm(Reg::X3, Reg::X19, 1);
    a.add_imm(true, Reg::X19, Reg::X19, 2);
    a.b(lbl_layout_done);

    a.bind(lbl_split);
    a.sub_r(true, Reg::X21, Reg::X21, Reg::X20);
    emit_copy_n(&mut a, Reg::X22, Reg::X20);
    a.mov_imm32(Reg::X3, u32::from(b'.'));
    a.strb_uimm(Reg::X3, Reg::X19, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    emit_copy_n(&mut a, Reg::X22, Reg::X21);

    a.bind(lbl_layout_done);
    a.sub_r(true, Reg::X0, Reg::X19, Reg::X23);

    a.bind(lbl_ret);
    a.ldp_x(Reg::X19, Reg::X20, Reg::SP, 128);
    a.ldp_x(Reg::X21, Reg::X22, Reg::SP, 144);
    a.ldp_x(Reg::X23, Reg::X24, Reg::SP, 160);
    a.ldp_x(Reg::FP, Reg::LR, Reg::SP, 176);
    a.add_imm(true, Reg::SP, Reg::SP, 192);
    a.ret();

    a.finish()?;
    Ok(a)
}
