//! Standalone AArch64 direct-syscall import trampolines for `env::*`
//! (benchmark inputs, stdio, clocks, CLI args, env vars, randomness, math, and string search).

use wtime_types::{FuncType, ValType};

use crate::x64::ir::Ty;
use crate::x64::standalone_rt::{
    POLICY_OFF_ALLOW_ALL_ENV, POLICY_OFF_ENV_COUNT, POLICY_OFF_ENV_PTRS,
};
use crate::x64::{
    HELPER_GOOSE_FMT_FLOAT, HELPER_STANDALONE_RESERVE_COPY, OFF_EXEC_ARGC, OFF_EXEC_ARGV,
    OFF_EXEC_CLOCK_ORIGIN, OFF_EXEC_ENVP, OFF_EXEC_OUTPUT_LIMIT, OFF_EXEC_POLICY_PTR,
    OFF_EXEC_PROG_NAME, TRAP_HOST,
};

use super::super::asm::{A64Asm, A64RelocTarget, Cond, Reg, VReg};
use super::super::lower::{CTX_REG, MEM_BASE_REG, SGP1, SGP3, emit_load_off};
use super::{
    CLOCK_MONOTONIC, CLOCK_REALTIME, SYS_GETRANDOM, SYS_NANOSLEEP, SYS_READ,
    emit_check_clock_policy, emit_check_range, emit_clock_ns, emit_coarsen_clock_ns, emit_syscall,
    emit_write_all,
};

pub(super) fn try_emit_import(mname: &str, fname: &str, ty: &FuncType) -> Option<A64Asm> {
    let mut a = A64Asm::new();
    let zext_param = |a: &mut A64Asm, reg: Reg, idx: usize| {
        if ty.params.get(idx) == Some(&ValType::I32) {
            a.uxtw(reg, reg);
        }
    };

    match (mname, fname) {
        ("env", "bench_input") => {
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -32);
            let lbl_skip_ws = a.new_label();
            let lbl_read_first = a.new_label();
            let lbl_have_first = a.new_label();
            let lbl_digits = a.new_label();
            let lbl_got_digit = a.new_label();
            let lbl_done = a.new_label();
            let lbl_fail = a.new_label();

            let emit_read1 = |a: &mut A64Asm| {
                let lp = a.new_label();
                a.bind(lp);
                a.movz(true, Reg::X0, 0, 0); // fd = 0
                a.add_imm(true, Reg::X1, Reg::SP, 16);
                a.mov_imm32(Reg::X2, 1);
                emit_syscall(a, SYS_READ);
                a.mov_imm64(Reg::X3, (-4i64) as u64);
                a.cmp_r(true, Reg::X0, Reg::X3);
                a.b_cond(Cond::Eq, lp);
            };

            a.movz(true, Reg::X12, 0, 0); // neg
            a.movz(true, Reg::X13, 0, 0); // acc
            a.mov_imm32(Reg::X14, 10);

            a.bind(lbl_skip_ws);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.cmp_imm(false, Reg::X9, u16::from(b' '));
            a.b_cond(Cond::Eq, lbl_skip_ws);
            a.sub_imm(false, Reg::X10, Reg::X9, 9);
            a.cmp_imm(false, Reg::X10, 5);
            a.b_cond(Cond::Lo, lbl_skip_ws);

            let lbl_not_minus = a.new_label();
            a.cmp_imm(false, Reg::X9, u16::from(b'-'));
            a.b_cond(Cond::Ne, lbl_not_minus);
            a.mov_imm32(Reg::X12, 1);
            a.b(lbl_read_first);
            a.bind(lbl_not_minus);
            a.cmp_imm(false, Reg::X9, u16::from(b'+'));
            a.b_cond(Cond::Ne, lbl_have_first);

            a.bind(lbl_read_first);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);

            a.bind(lbl_have_first);
            a.sub_imm(false, Reg::X9, Reg::X9, u16::from(b'0'));
            a.cmp_imm(false, Reg::X9, 10);
            a.b_cond(Cond::Hs, lbl_fail);
            a.b(lbl_got_digit);

            a.bind(lbl_digits);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_done);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.sub_imm(false, Reg::X9, Reg::X9, u16::from(b'0'));
            a.cmp_imm(false, Reg::X9, 10);
            a.b_cond(Cond::Hs, lbl_done);

            a.bind(lbl_got_digit);
            a.mul(true, Reg::X13, Reg::X13, Reg::X14);
            a.uxtw(Reg::X9, Reg::X9);
            a.add_r(true, Reg::X13, Reg::X13, Reg::X9);
            a.b(lbl_digits);

            a.bind(lbl_done);
            a.mov_r(true, Reg::X0, Reg::X13);
            let lbl_pos = a.new_label();
            a.cbz(false, Reg::X12, lbl_pos);
            a.neg_r(true, Reg::X0, Reg::X0);
            a.bind(lbl_pos);
            if ty.results.first() == Some(&ValType::I32) {
                a.uxtw(Reg::X0, Reg::X0);
            }
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 32);
            a.movz(false, SGP1, 0, 0);
            a.ret();

            a.bind(lbl_fail);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 32);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "bench_input_f64") => {
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -64);
            let ten_off = a.add_local_rodata(8, &10.0f64.to_bits().to_le_bytes());
            let emit_read1 = |a: &mut A64Asm| {
                let lp = a.new_label();
                a.bind(lp);
                a.movz(true, Reg::X0, 0, 0);
                a.add_imm(true, Reg::X1, Reg::SP, 16);
                a.mov_imm32(Reg::X2, 1);
                emit_syscall(a, SYS_READ);
                a.mov_imm64(Reg::X3, (-4i64) as u64);
                a.cmp_r(true, Reg::X0, Reg::X3);
                a.b_cond(Cond::Eq, lp);
            };
            let lbl_ws = a.new_label();
            let lbl_after_sign = a.new_label();
            let lbl_read_after_sign = a.new_label();
            let lbl_int_lp = a.new_label();
            let lbl_frac_lp = a.new_label();
            let lbl_exp_sign = a.new_label();
            let lbl_exp_lp = a.new_label();
            let lbl_scale = a.new_label();
            let lbl_scale_pos = a.new_label();
            let lbl_scale_neg = a.new_label();
            let lbl_finish = a.new_label();
            let lbl_fail = a.new_label();

            // [SP+24]=neg, [SP+32]=exp10 (i64), [SP+40]=any_digit, X12=mant, X13=mant_digits, X14=10
            a.str_uimm(true, Reg::XZR, Reg::SP, 24);
            a.str_uimm(true, Reg::XZR, Reg::SP, 32);
            a.str_uimm(true, Reg::XZR, Reg::SP, 40);
            a.movz(true, Reg::X12, 0, 0);
            a.movz(true, Reg::X13, 0, 0);
            a.mov_imm32(Reg::X14, 10);

            a.bind(lbl_ws);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.cmp_imm(false, Reg::X9, u16::from(b' '));
            a.b_cond(Cond::Eq, lbl_ws);
            a.sub_imm(false, Reg::X10, Reg::X9, 9);
            a.cmp_imm(false, Reg::X10, 5);
            a.b_cond(Cond::Lo, lbl_ws);

            let lbl_not_m = a.new_label();
            a.cmp_imm(false, Reg::X9, u16::from(b'-'));
            a.b_cond(Cond::Ne, lbl_not_m);
            a.mov_imm32(Reg::X3, 1);
            a.str_uimm(true, Reg::X3, Reg::SP, 24);
            a.b(lbl_read_after_sign);
            a.bind(lbl_not_m);
            a.cmp_imm(false, Reg::X9, u16::from(b'+'));
            a.b_cond(Cond::Ne, lbl_after_sign);

            a.bind(lbl_read_after_sign);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);

            a.bind(lbl_after_sign);
            let lbl_check_dot = a.new_label();
            a.bind(lbl_int_lp);
            a.sub_imm(false, Reg::X10, Reg::X9, u16::from(b'0'));
            a.cmp_imm(false, Reg::X10, 10);
            a.b_cond(Cond::Hs, lbl_check_dot);
            a.mov_imm32(Reg::X3, 1);
            a.str_uimm(true, Reg::X3, Reg::SP, 40);
            let lbl_int_ovf = a.new_label();
            let lbl_int_next = a.new_label();
            a.cmp_imm(true, Reg::X13, 18);
            a.b_cond(Cond::Hs, lbl_int_ovf);
            a.mul(true, Reg::X12, Reg::X12, Reg::X14);
            a.uxtw(Reg::X10, Reg::X10);
            a.add_r(true, Reg::X12, Reg::X12, Reg::X10);
            a.add_imm(true, Reg::X13, Reg::X13, 1);
            a.b(lbl_int_next);
            a.bind(lbl_int_ovf);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
            a.add_imm(true, Reg::X3, Reg::X3, 1);
            a.str_uimm(true, Reg::X3, Reg::SP, 32);
            a.bind(lbl_int_next);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_scale);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.b(lbl_int_lp);

            a.bind(lbl_check_dot);
            let lbl_check_exp = a.new_label();
            a.cmp_imm(false, Reg::X9, u16::from(b'.'));
            a.b_cond(Cond::Ne, lbl_check_exp);
            a.bind(lbl_frac_lp);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_scale);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.sub_imm(false, Reg::X10, Reg::X9, u16::from(b'0'));
            a.cmp_imm(false, Reg::X10, 10);
            a.b_cond(Cond::Hs, lbl_check_exp);
            a.mov_imm32(Reg::X3, 1);
            a.str_uimm(true, Reg::X3, Reg::SP, 40);
            a.cmp_imm(true, Reg::X13, 18);
            a.b_cond(Cond::Hs, lbl_frac_lp);
            a.mul(true, Reg::X12, Reg::X12, Reg::X14);
            a.uxtw(Reg::X10, Reg::X10);
            a.add_r(true, Reg::X12, Reg::X12, Reg::X10);
            a.add_imm(true, Reg::X13, Reg::X13, 1);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
            a.sub_imm(true, Reg::X3, Reg::X3, 1);
            a.str_uimm(true, Reg::X3, Reg::SP, 32);
            a.b(lbl_frac_lp);

            a.bind(lbl_check_exp);
            a.cmp_imm(false, Reg::X9, u16::from(b'e'));
            a.b_cond(Cond::Eq, lbl_exp_sign);
            a.cmp_imm(false, Reg::X9, u16::from(b'E'));
            a.b_cond(Cond::Ne, lbl_scale);
            a.bind(lbl_exp_sign);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.movz(true, Reg::X6, 0, 0); // exp_neg
            a.movz(true, Reg::X7, 0, 0); // exp_val
            let lbl_e_not_m = a.new_label();
            let lbl_e_have = a.new_label();
            a.cmp_imm(false, Reg::X9, u16::from(b'-'));
            a.b_cond(Cond::Ne, lbl_e_not_m);
            a.mov_imm32(Reg::X6, 1);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.b(lbl_e_have);
            a.bind(lbl_e_not_m);
            a.cmp_imm(false, Reg::X9, u16::from(b'+'));
            a.b_cond(Cond::Ne, lbl_e_have);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.bind(lbl_e_have);
            a.bind(lbl_exp_lp);
            a.sub_imm(false, Reg::X10, Reg::X9, u16::from(b'0'));
            a.cmp_imm(false, Reg::X10, 10);
            let lbl_exp_done = a.new_label();
            a.b_cond(Cond::Hs, lbl_exp_done);
            a.mul(true, Reg::X7, Reg::X7, Reg::X14);
            a.uxtw(Reg::X10, Reg::X10);
            a.add_r(true, Reg::X7, Reg::X7, Reg::X10);
            emit_read1(&mut a);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_exp_done);
            a.ldrb_uimm(Reg::X9, Reg::SP, 16);
            a.b(lbl_exp_lp);
            a.bind(lbl_exp_done);
            let lbl_e_pos = a.new_label();
            a.cbz(false, Reg::X6, lbl_e_pos);
            a.neg_r(true, Reg::X7, Reg::X7);
            a.bind(lbl_e_pos);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
            a.add_r(true, Reg::X3, Reg::X3, Reg::X7);
            a.str_uimm(true, Reg::X3, Reg::SP, 32);

            a.bind(lbl_scale);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 40);
            a.cbz(true, Reg::X3, lbl_fail);
            a.ucvtf(true, true, VReg::V0, Reg::X12);
            a.adr_reloc(Reg::X3, A64RelocTarget::LocalRodata(ten_off));
            a.ldr_d_uimm(VReg::V1, Reg::X3, 0);
            a.ldr_uimm(true, Reg::X4, Reg::SP, 32);
            a.cbz(true, Reg::X4, lbl_finish);
            a.cmp_imm(true, Reg::X4, 0);
            a.b_cond(Cond::Lt, lbl_scale_neg);
            a.bind(lbl_scale_pos);
            a.fmul(true, VReg::V0, VReg::V0, VReg::V1);
            a.sub_imm(true, Reg::X4, Reg::X4, 1);
            a.cbnz(true, Reg::X4, lbl_scale_pos);
            a.b(lbl_finish);
            a.bind(lbl_scale_neg);
            a.neg_r(true, Reg::X4, Reg::X4);
            let lbl_sn_lp = a.new_label();
            a.bind(lbl_sn_lp);
            a.fdiv(true, VReg::V0, VReg::V0, VReg::V1);
            a.sub_imm(true, Reg::X4, Reg::X4, 1);
            a.cbnz(true, Reg::X4, lbl_sn_lp);

            a.bind(lbl_finish);
            let lbl_ret_ok = a.new_label();
            a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
            a.cbz(true, Reg::X3, lbl_ret_ok);
            a.fneg(true, VReg::V0, VReg::V0);
            a.bind(lbl_ret_ok);
            if ty.results.first() == Some(&ValType::F32) {
                a.fcvt_s_d(VReg::V0, VReg::V0);
            }
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 64);
            a.movz(false, SGP1, 0, 0);
            a.ret();

            a.bind(lbl_fail);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 64);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_write_stdout") | ("env", "gs_os_write_stderr") => {
            let fd = if fname == "gs_os_write_stdout" { 1 } else { 2 };
            if ty.params.len() == 1 {
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
            }
            let lbl_oob = a.new_label();
            let lbl_ok = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.cbz(true, Reg::X1, lbl_ok);
            a.add_r(true, Reg::X12, MEM_BASE_REG, Reg::X0);
            a.mov_r(true, Reg::X13, Reg::X1);
            a.mov_imm32(Reg::X14, fd);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.bind(lbl_ok);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_clock_ns" | "bench_clock" | "gs_os_time_ns") => {
            let lbl_allowed = a.new_label();
            emit_check_clock_policy(&mut a);
            a.b_cond(Cond::Ne, lbl_allowed);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_allowed);
            a.sub_imm(true, Reg::SP, Reg::SP, 32);
            if fname == "gs_os_time_ns" {
                emit_clock_ns(&mut a, CLOCK_REALTIME, 0);
            } else {
                emit_clock_ns(&mut a, CLOCK_MONOTONIC, 0);
                emit_load_off(
                    &mut a,
                    Ty::I64,
                    Some(Reg::X3),
                    None,
                    CTX_REG,
                    OFF_EXEC_CLOCK_ORIGIN,
                    SGP3,
                );
                a.sub_r(true, Reg::X0, Reg::X0, Reg::X3);
            }
            emit_coarsen_clock_ns(&mut a);
            a.add_imm(true, Reg::SP, Reg::SP, 32);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_os_arg_count") => {
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X0),
                None,
                CTX_REG,
                OFF_EXEC_ARGC,
                SGP3,
            );
            a.add_imm(true, Reg::X0, Reg::X0, 1);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_os_arg") => {
            if ty.params.first() == Some(&ValType::I32) {
                a.sxtw(Reg::X0, Reg::X0);
            }
            zext_param(&mut a, Reg::X1, 1);
            let lbl_noop = a.new_label();
            let lbl_prog = a.new_label();
            let lbl_got = a.new_label();
            let lbl_sl = a.new_label();
            let lbl_sl_done = a.new_label();
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_noop);
            a.b_cond(Cond::Eq, lbl_prog);
            a.sub_imm(true, Reg::X0, Reg::X0, 1);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X2),
                None,
                CTX_REG,
                OFF_EXEC_ARGC,
                SGP3,
            );
            a.cmp_r(true, Reg::X0, Reg::X2);
            a.b_cond(Cond::Hs, lbl_noop);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X3),
                None,
                CTX_REG,
                OFF_EXEC_ARGV,
                SGP3,
            );
            a.ldr_reg_scaled(true, Reg::X4, Reg::X3, Reg::X0, false);
            a.b(lbl_got);
            a.bind(lbl_prog);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                OFF_EXEC_PROG_NAME,
                SGP3,
            );
            a.bind(lbl_got);
            a.movz(true, Reg::X2, 0, 0);
            a.bind(lbl_sl);
            a.ldrb_reg(Reg::X3, Reg::X4, Reg::X2, false);
            a.cbz(false, Reg::X3, lbl_sl_done);
            a.add_imm(true, Reg::X2, Reg::X2, 1);
            a.b(lbl_sl);
            a.bind(lbl_sl_done);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -16);
            a.mov_r(true, Reg::X0, Reg::X1); // control
            a.mov_r(true, Reg::X1, Reg::X4); // host_ptr
            // X2 = len
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 16);
            a.ret();
            a.bind(lbl_noop);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_os_getenv") => {
            if ty.params.len() == 2 {
                zext_param(&mut a, Reg::X1, 1);
                a.mov_r(true, Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
                zext_param(&mut a, Reg::X2, 2);
            }
            let lbl_oob = a.new_label();
            let lbl_ret0 = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -48);
            a.add_r(true, Reg::X9, MEM_BASE_REG, Reg::X0);
            a.str_uimm(true, Reg::X9, Reg::SP, 16); // name_host
            a.str_uimm(true, Reg::X1, Reg::SP, 24); // name_len
            a.str_uimm(true, Reg::X2, Reg::SP, 32); // control
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X10),
                None,
                CTX_REG,
                OFF_EXEC_POLICY_PTR,
                SGP3,
            );
            a.cbz(true, Reg::X10, lbl_ret0);
            let lbl_allowed = a.new_label();
            a.ldr_uimm(true, Reg::X3, Reg::X10, POLICY_OFF_ALLOW_ALL_ENV as u32);
            a.cbnz(true, Reg::X3, lbl_allowed);
            a.ldr_uimm(true, Reg::X11, Reg::X10, POLICY_OFF_ENV_COUNT as u32);
            a.add_imm(true, Reg::X12, Reg::X10, POLICY_OFF_ENV_PTRS as u16);
            a.movz(true, Reg::X13, 0, 0);
            let lbl_chk = a.new_label();
            let lbl_cmp = a.new_label();
            let lbl_next = a.new_label();
            let lbl_end = a.new_label();
            a.bind(lbl_chk);
            a.cmp_r(true, Reg::X13, Reg::X11);
            a.b_cond(Cond::Hs, lbl_ret0);
            a.ldr_reg_scaled(true, Reg::X3, Reg::X12, Reg::X13, false);
            a.movz(true, Reg::X4, 0, 0);
            a.bind(lbl_cmp);
            a.cmp_r(true, Reg::X4, Reg::X1);
            a.b_cond(Cond::Hs, lbl_end);
            a.ldrb_reg(Reg::X5, Reg::X3, Reg::X4, false);
            a.ldrb_reg(Reg::X6, Reg::X9, Reg::X4, false);
            a.cmp_r(false, Reg::X5, Reg::X6);
            a.b_cond(Cond::Ne, lbl_next);
            a.add_imm(true, Reg::X4, Reg::X4, 1);
            a.b(lbl_cmp);
            a.bind(lbl_end);
            a.ldrb_reg(Reg::X5, Reg::X3, Reg::X4, false);
            a.cbz(false, Reg::X5, lbl_allowed);
            a.bind(lbl_next);
            a.add_imm(true, Reg::X13, Reg::X13, 1);
            a.b(lbl_chk);

            a.bind(lbl_allowed);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X10),
                None,
                CTX_REG,
                OFF_EXEC_ENVP,
                SGP3,
            );
            a.cbz(true, Reg::X10, lbl_ret0);
            a.ldr_uimm(true, Reg::X9, Reg::SP, 16);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 24);
            let lbl_ep = a.new_label();
            let lbl_ecmp = a.new_label();
            let lbl_ehit = a.new_label();
            let lbl_enext = a.new_label();
            a.bind(lbl_ep);
            a.ldr_uimm(true, Reg::X3, Reg::X10, 0);
            a.cbz(true, Reg::X3, lbl_ret0);
            a.movz(true, Reg::X4, 0, 0);
            a.bind(lbl_ecmp);
            a.cmp_r(true, Reg::X4, Reg::X1);
            a.b_cond(Cond::Hs, lbl_ehit);
            a.ldrb_reg(Reg::X5, Reg::X3, Reg::X4, false);
            a.ldrb_reg(Reg::X6, Reg::X9, Reg::X4, false);
            a.cmp_r(false, Reg::X5, Reg::X6);
            a.b_cond(Cond::Ne, lbl_enext);
            a.add_imm(true, Reg::X4, Reg::X4, 1);
            a.b(lbl_ecmp);
            a.bind(lbl_ehit);
            a.ldrb_reg(Reg::X5, Reg::X3, Reg::X4, false);
            a.cmp_imm(false, Reg::X5, u16::from(b'='));
            a.b_cond(Cond::Ne, lbl_enext);
            // Found: val_ptr = X3 + X1 + 1
            a.add_r(true, Reg::X1, Reg::X3, Reg::X1);
            a.add_imm(true, Reg::X1, Reg::X1, 1);
            a.movz(true, Reg::X2, 0, 0);
            let lbl_vl = a.new_label();
            let lbl_vld = a.new_label();
            a.bind(lbl_vl);
            a.ldrb_reg(Reg::X5, Reg::X1, Reg::X2, false);
            a.cbz(false, Reg::X5, lbl_vld);
            a.add_imm(true, Reg::X2, Reg::X2, 1);
            a.b(lbl_vl);
            a.bind(lbl_vld);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32); // control
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.mov_imm32(Reg::X0, 1);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 48);
            a.ret();

            a.bind(lbl_enext);
            a.add_imm(true, Reg::X10, Reg::X10, 8);
            a.b(lbl_ep);

            a.bind(lbl_ret0);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 48);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_random_u64") => {
            let lbl_retry = a.new_label();
            let lbl_fail = a.new_label();
            let lbl_done = a.new_label();
            a.sub_imm(true, Reg::SP, Reg::SP, 16);
            a.bind(lbl_retry);
            a.mov_r(true, Reg::X0, Reg::SP);
            a.mov_imm32(Reg::X1, 8);
            a.movz(true, Reg::X2, 0, 0);
            emit_syscall(&mut a, SYS_GETRANDOM);
            a.mov_imm64(Reg::X3, (-4i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X3);
            a.b_cond(Cond::Eq, lbl_retry);
            a.cmp_imm(true, Reg::X0, 8);
            a.b_cond(Cond::Ne, lbl_fail);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 0);
            a.b(lbl_done);
            a.bind(lbl_fail);
            a.movz(true, Reg::X0, 0, 0);
            a.bind(lbl_done);
            a.add_imm(true, Reg::SP, Reg::SP, 16);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_os_random_bytes") => {
            if ty.params.len() == 1 {
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
            }
            let lbl_oob = a.new_label();
            let lbl_lp = a.new_label();
            let lbl_ok = a.new_label();
            let lbl_fail = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.add_r(true, Reg::X9, MEM_BASE_REG, Reg::X0);
            a.mov_r(true, Reg::X10, Reg::X1);
            a.bind(lbl_lp);
            a.cbz(true, Reg::X10, lbl_ok);
            a.mov_r(true, Reg::X0, Reg::X9);
            a.mov_r(true, Reg::X1, Reg::X10);
            a.movz(true, Reg::X2, 0, 0);
            emit_syscall(&mut a, SYS_GETRANDOM);
            a.mov_imm64(Reg::X3, (-4i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X3);
            a.b_cond(Cond::Eq, lbl_lp);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.add_r(true, Reg::X9, Reg::X9, Reg::X0);
            a.sub_r(true, Reg::X10, Reg::X10, Reg::X0);
            a.b(lbl_lp);
            a.bind(lbl_ok);
            a.mov_imm32(Reg::X0, 1);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_fail);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_sleep_ms") => {
            if ty.params[0] == ValType::I32 {
                a.sxtw(Reg::X0, Reg::X0);
            }
            let lbl_done = a.new_label();
            let lbl_retry = a.new_label();
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_done);
            a.sub_imm(true, Reg::SP, Reg::SP, 32);
            a.mov_imm32(Reg::X1, 1000);
            a.udiv(true, Reg::X2, Reg::X0, Reg::X1);
            a.msub(true, Reg::X3, Reg::X2, Reg::X1, Reg::X0);
            a.mov_imm32(Reg::X4, 1_000_000);
            a.mul(true, Reg::X3, Reg::X3, Reg::X4);
            a.str_uimm(true, Reg::X2, Reg::SP, 0);
            a.str_uimm(true, Reg::X3, Reg::SP, 8);
            a.bind(lbl_retry);
            a.mov_r(true, Reg::X0, Reg::SP);
            a.add_imm(true, Reg::X1, Reg::SP, 16);
            emit_syscall(&mut a, SYS_NANOSLEEP);
            a.mov_imm64(Reg::X3, (-4i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X3);
            let lbl_fin = a.new_label();
            a.b_cond(Cond::Ne, lbl_fin);
            a.ldr_uimm(true, Reg::X2, Reg::SP, 16);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
            a.str_uimm(true, Reg::X2, Reg::SP, 0);
            a.str_uimm(true, Reg::X3, Reg::SP, 8);
            a.b(lbl_retry);
            a.bind(lbl_fin);
            a.add_imm(true, Reg::SP, Reg::SP, 32);
            a.bind(lbl_done);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_trim_memory") => {
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "frexp") => {
            zext_param(&mut a, Reg::X0, 1);
            let lbl_oob = a.new_label();
            let lbl_normal = a.new_label();
            let lbl_write = a.new_label();
            a.mov_imm32(Reg::X1, 4);
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.movz(true, Reg::X2, 0, 0); // exp_out
            a.fmov_gp_from_fp(true, Reg::X3, VReg::V0);
            a.lsl_imm(true, Reg::X4, Reg::X3, 1);
            a.cbz(true, Reg::X4, lbl_write);
            a.lsr_imm(true, Reg::X4, Reg::X4, 53);
            a.cmp_imm(false, Reg::X4, 0x7ff);
            a.b_cond(Cond::Eq, lbl_write);
            a.cbnz(false, Reg::X4, lbl_normal);
            a.mov_imm64(Reg::X5, 1077u64 << 52);
            a.fmov_fp_from_gp(true, VReg::V1, Reg::X5);
            a.fmul(true, VReg::V0, VReg::V0, VReg::V1);
            a.fmov_gp_from_fp(true, Reg::X3, VReg::V0);
            a.lsl_imm(true, Reg::X4, Reg::X3, 1);
            a.lsr_imm(true, Reg::X4, Reg::X4, 53);
            a.sub_imm(false, Reg::X2, Reg::X2, 54);
            a.bind(lbl_normal);
            a.add_r(false, Reg::X2, Reg::X2, Reg::X4);
            a.sub_imm(false, Reg::X2, Reg::X2, 1022);
            a.mov_imm64(Reg::X5, 0x800f_ffff_ffff_ffff);
            a.and_r(true, Reg::X3, Reg::X3, Reg::X5);
            a.mov_imm64(Reg::X5, 1022u64 << 52);
            a.orr_r(true, Reg::X3, Reg::X3, Reg::X5);
            a.fmov_fp_from_gp(true, VReg::V0, Reg::X3);
            a.bind(lbl_write);
            a.add_r(true, Reg::X5, MEM_BASE_REG, Reg::X0);
            a.str_uimm(false, Reg::X2, Reg::X5, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "ldexp") => {
            a.sxtw(Reg::X0, Reg::X0);
            let lbl_end = a.new_label();
            let lbl_pos = a.new_label();
            let lbl_neg = a.new_label();
            let lbl_ub = a.new_label();
            let lbl_lb = a.new_label();
            let lbl_final = a.new_label();
            a.fmov_gp_from_fp(true, Reg::X1, VReg::V0);
            a.lsl_imm(true, Reg::X1, Reg::X1, 1);
            a.cbz(true, Reg::X1, lbl_end);
            a.lsr_imm(true, Reg::X1, Reg::X1, 53);
            a.cmp_imm(false, Reg::X1, 0x7ff);
            a.b_cond(Cond::Eq, lbl_end);
            a.mov_imm64(Reg::X2, 4096);
            a.cmp_r(true, Reg::X0, Reg::X2);
            a.b_cond(Cond::Le, lbl_ub);
            a.mov_r(true, Reg::X0, Reg::X2);
            a.bind(lbl_ub);
            a.mov_imm64(Reg::X2, (-4096i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X2);
            a.b_cond(Cond::Ge, lbl_lb);
            a.mov_r(true, Reg::X0, Reg::X2);
            a.bind(lbl_lb);
            a.bind(lbl_pos);
            a.cmp_imm(true, Reg::X0, 1023);
            a.b_cond(Cond::Le, lbl_neg);
            a.mov_imm64(Reg::X1, 2046u64 << 52);
            a.fmov_fp_from_gp(true, VReg::V1, Reg::X1);
            a.fmul(true, VReg::V0, VReg::V0, VReg::V1);
            a.sub_imm(true, Reg::X0, Reg::X0, 1023);
            a.b(lbl_pos);
            a.bind(lbl_neg);
            a.mov_imm64(Reg::X2, (-1022i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X2);
            a.b_cond(Cond::Ge, lbl_final);
            a.mov_imm64(Reg::X1, 54u64 << 52);
            a.fmov_fp_from_gp(true, VReg::V1, Reg::X1);
            a.fmul(true, VReg::V0, VReg::V0, VReg::V1);
            a.add_imm(true, Reg::X0, Reg::X0, 969);
            a.b(lbl_neg);
            a.bind(lbl_final);
            a.add_imm(true, Reg::X0, Reg::X0, 1023);
            a.lsl_imm(true, Reg::X0, Reg::X0, 52);
            a.fmov_fp_from_gp(true, VReg::V1, Reg::X0);
            a.fmul(true, VReg::V0, VReg::V0, VReg::V1);
            a.bind(lbl_end);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_f64_digits") => {
            if ty.params.len() == 3 {
                zext_param(&mut a, Reg::X1, 2);
                a.mov_r(true, Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 1);
                zext_param(&mut a, Reg::X1, 2);
                zext_param(&mut a, Reg::X2, 3);
            }
            let lbl_oob = a.new_label();
            let lbl_done = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.mov_imm32(Reg::X3, 8);
            emit_check_range(&mut a, Reg::X2, Reg::X3, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -80);
            a.str_uimm(true, Reg::X0, Reg::SP, 48);
            a.str_uimm(true, Reg::X1, Reg::SP, 56);
            a.str_uimm(true, Reg::X2, Reg::SP, 64);
            a.add_imm(true, Reg::X0, Reg::SP, 16);
            a.mov_imm32(Reg::X1, 2);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_GOOSE_FMT_FLOAT));
            a.cbz(true, Reg::X0, lbl_done);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 56);
            a.cmp_r(true, Reg::X0, Reg::X1);
            a.csel(true, Reg::X0, Reg::X1, Reg::X0, Cond::Hi);
            a.ldr_uimm(true, Reg::X2, Reg::SP, 48);
            a.add_r(true, Reg::X2, MEM_BASE_REG, Reg::X2);
            a.add_imm(true, Reg::X3, Reg::SP, 16);
            a.movz(true, Reg::X4, 0, 0);
            let lbl_cp = a.new_label();
            let lbl_cp_done = a.new_label();
            a.bind(lbl_cp);
            a.cmp_r(true, Reg::X4, Reg::X0);
            a.b_cond(Cond::Hs, lbl_cp_done);
            a.ldrb_reg(Reg::X5, Reg::X3, Reg::X4, false);
            a.strb_reg(Reg::X5, Reg::X2, Reg::X4, false);
            a.add_imm(true, Reg::X4, Reg::X4, 1);
            a.b(lbl_cp);
            a.bind(lbl_cp_done);
            a.ldr_uimm(true, Reg::X5, Reg::SP, 40); // [SP+16+24] = point
            a.ldr_uimm(true, Reg::X6, Reg::SP, 64);
            a.add_r(true, Reg::X6, MEM_BASE_REG, Reg::X6);
            a.str_uimm(true, Reg::X5, Reg::X6, 0);
            a.bind(lbl_done);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 80);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_read_stdin" | "gs_os_read_stdin_max") => {
            let has_max = fname == "gs_os_read_stdin_max";
            zext_param(&mut a, Reg::X0, 0);
            if has_max && ty.params[1] == ValType::I32 {
                a.sxtw(Reg::X1, Reg::X1);
            }
            let lbl_early0 = a.new_label();
            let lbl_lp = a.new_label();
            let lbl_rlp = a.new_label();
            let lbl_done = a.new_label();
            let lbl_trap = a.new_label();
            let lbl_leave = a.new_label();
            if has_max {
                a.cmp_imm(true, Reg::X1, 0);
                a.b_cond(Cond::Le, lbl_early0);
            }
            // Frame 1088B: [SP+0]=FP/LR, [SP+16]=ctrl, [SP+24]=rem, [SP+32]=total, [SP+48..1072]=buf[1024]
            a.sub_imm(true, Reg::SP, Reg::SP, 1088);
            a.stp_x(Reg::FP, Reg::LR, Reg::SP, 0);
            a.str_uimm(true, Reg::X0, Reg::SP, 16);
            if has_max {
                a.str_uimm(true, Reg::X1, Reg::SP, 24);
            }
            a.str_uimm(true, Reg::XZR, Reg::SP, 32);
            a.bind(lbl_lp);
            a.mov_imm32(Reg::X2, 1024);
            if has_max {
                a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
                a.cbz(true, Reg::X3, lbl_done);
                a.cmp_r(true, Reg::X3, Reg::X2);
                a.csel(true, Reg::X2, Reg::X3, Reg::X2, Cond::Lo);
            }
            a.mov_r(true, Reg::X9, Reg::X2);
            a.bind(lbl_rlp);
            a.movz(true, Reg::X0, 0, 0);
            a.add_imm(true, Reg::X1, Reg::SP, 48);
            a.mov_r(true, Reg::X2, Reg::X9);
            emit_syscall(&mut a, SYS_READ);
            a.mov_imm64(Reg::X3, (-4i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X3);
            a.b_cond(Cond::Eq, lbl_rlp);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_done);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
            a.adds_r(true, Reg::X3, Reg::X3, Reg::X0);
            a.b_cond(Cond::Hs, lbl_trap);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                OFF_EXEC_OUTPUT_LIMIT,
                SGP3,
            );
            a.cmp_r(true, Reg::X3, Reg::X4);
            a.b_cond(Cond::Hi, lbl_trap);
            a.str_uimm(true, Reg::X3, Reg::SP, 32);
            if has_max {
                a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
                a.sub_r(true, Reg::X3, Reg::X3, Reg::X0);
                a.str_uimm(true, Reg::X3, Reg::SP, 24);
            }
            a.mov_r(true, Reg::X2, Reg::X0);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.add_imm(true, Reg::X1, Reg::SP, 48);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.cbnz(false, SGP1, lbl_leave);
            a.b(lbl_lp);
            a.bind(lbl_done);
            if has_max {
                a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
                a.cmp_imm(true, Reg::X3, 0);
                a.mov_imm32(Reg::X1, 1);
                a.csel(true, Reg::X0, Reg::X1, Reg::XZR, Cond::Ne);
            }
            a.movz(false, SGP1, 0, 0);
            a.b(lbl_leave);
            a.bind(lbl_trap);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.bind(lbl_leave);
            a.ldp_x(Reg::FP, Reg::LR, Reg::SP, 0);
            a.add_imm(true, Reg::SP, Reg::SP, 1088);
            a.ret();
            if has_max {
                a.bind(lbl_early0);
                a.movz(true, Reg::X0, 0, 0);
                a.movz(false, SGP1, 0, 0);
                a.ret();
            }
        }
        ("env", "gs_os_read_line") => {
            zext_param(&mut a, Reg::X0, 0);
            let lbl_lp = a.new_label();
            let lbl_r1 = a.new_label();
            let lbl_eof = a.new_label();
            let lbl_nocr = a.new_label();
            let lbl_skip_flush = a.new_label();
            let lbl_ret0 = a.new_label();
            let lbl_trap = a.new_label();
            let lbl_leave = a.new_label();
            // Frame 1120B: [SP+0]=FP/LR, [SP+16]=ctrl, [SP+24]=total, [SP+32]=got_any, [SP+40]=count, [SP+48]=byte, [SP+64..1088]=buf[1024]
            a.sub_imm(true, Reg::SP, Reg::SP, 1120);
            a.stp_x(Reg::FP, Reg::LR, Reg::SP, 0);
            a.str_uimm(true, Reg::X0, Reg::SP, 16);
            a.str_uimm(true, Reg::XZR, Reg::SP, 24);
            a.str_uimm(true, Reg::XZR, Reg::SP, 32);
            a.str_uimm(true, Reg::XZR, Reg::SP, 40);
            a.bind(lbl_lp);
            a.ldr_uimm(true, Reg::X9, Reg::SP, 40);
            let lbl_nf = a.new_label();
            a.cmp_imm(true, Reg::X9, 1024);
            a.b_cond(Cond::Lo, lbl_nf);
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            a.ldrb_uimm(Reg::X3, Reg::X1, 1023);
            let lbl_fa = a.new_label();
            a.cmp_imm(false, Reg::X3, u16::from(b'\r'));
            a.b_cond(Cond::Ne, lbl_fa);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.mov_imm32(Reg::X2, 1023);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.cbnz(false, SGP1, lbl_leave);
            a.mov_imm32(Reg::X3, u32::from(b'\r'));
            a.strb_uimm(Reg::X3, Reg::SP, 64);
            a.mov_imm32(Reg::X9, 1);
            a.str_uimm(true, Reg::X9, Reg::SP, 40);
            a.b(lbl_nf);
            a.bind(lbl_fa);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            a.mov_imm32(Reg::X2, 1024);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.cbnz(false, SGP1, lbl_leave);
            a.str_uimm(true, Reg::XZR, Reg::SP, 40);
            a.bind(lbl_nf);
            a.bind(lbl_r1);
            a.movz(true, Reg::X0, 0, 0);
            a.add_imm(true, Reg::X1, Reg::SP, 48);
            a.mov_imm32(Reg::X2, 1);
            emit_syscall(&mut a, SYS_READ);
            a.mov_imm64(Reg::X3, (-4i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X3);
            a.b_cond(Cond::Eq, lbl_r1);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_eof);
            a.mov_imm32(Reg::X3, 1);
            a.str_uimm(true, Reg::X3, Reg::SP, 32);
            a.ldrb_uimm(Reg::X4, Reg::SP, 48);
            a.cmp_imm(false, Reg::X4, u16::from(b'\n'));
            a.b_cond(Cond::Eq, lbl_eof);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
            a.add_imm(true, Reg::X3, Reg::X3, 1);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X5),
                None,
                CTX_REG,
                OFF_EXEC_OUTPUT_LIMIT,
                SGP3,
            );
            a.cmp_r(true, Reg::X3, Reg::X5);
            a.b_cond(Cond::Hi, lbl_trap);
            a.str_uimm(true, Reg::X3, Reg::SP, 24);
            a.ldr_uimm(true, Reg::X9, Reg::SP, 40);
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            a.strb_reg(Reg::X4, Reg::X1, Reg::X9, false);
            a.add_imm(true, Reg::X9, Reg::X9, 1);
            a.str_uimm(true, Reg::X9, Reg::SP, 40);
            a.b(lbl_lp);
            a.bind(lbl_eof);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
            a.cbz(true, Reg::X3, lbl_ret0);
            a.ldr_uimm(true, Reg::X9, Reg::SP, 40);
            a.cbz(true, Reg::X9, lbl_skip_flush);
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            a.sub_imm(true, Reg::X3, Reg::X9, 1);
            a.ldrb_reg(Reg::X4, Reg::X1, Reg::X3, false);
            a.cmp_imm(false, Reg::X4, u16::from(b'\r'));
            a.b_cond(Cond::Ne, lbl_nocr);
            a.mov_r(true, Reg::X9, Reg::X3);
            a.bind(lbl_nocr);
            a.cbz(true, Reg::X9, lbl_skip_flush);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            a.mov_r(true, Reg::X2, Reg::X9);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.cbnz(false, SGP1, lbl_leave);
            a.bind(lbl_skip_flush);
            a.mov_imm32(Reg::X0, 1);
            a.movz(false, SGP1, 0, 0);
            a.b(lbl_leave);
            a.bind(lbl_ret0);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.b(lbl_leave);
            a.bind(lbl_trap);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.bind(lbl_leave);
            a.ldp_x(Reg::FP, Reg::LR, Reg::SP, 0);
            a.add_imm(true, Reg::SP, Reg::SP, 1120);
            a.ret();
        }
        ("env", "gs_find_any") => {
            if ty.params.len() == 2 {
                zext_param(&mut a, Reg::X1, 1);
                a.mov_r(true, Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
                zext_param(&mut a, Reg::X2, 2);
            }
            let lbl_oob = a.new_label();
            let lbl_lp = a.new_label();
            let lbl_nf = a.new_label();
            let lbl_found = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.mov_imm32(Reg::X3, 256);
            emit_check_range(&mut a, Reg::X2, Reg::X3, lbl_oob);
            a.add_r(true, Reg::X4, MEM_BASE_REG, Reg::X0);
            a.add_r(true, Reg::X5, MEM_BASE_REG, Reg::X2);
            a.movz(true, Reg::X0, 0, 0);
            a.bind(lbl_lp);
            a.cmp_r(true, Reg::X0, Reg::X1);
            a.b_cond(Cond::Hs, lbl_nf);
            a.ldrb_reg(Reg::X6, Reg::X4, Reg::X0, false);
            a.ldrb_reg(Reg::X7, Reg::X5, Reg::X6, false);
            a.cbnz(false, Reg::X7, lbl_found);
            a.add_imm(true, Reg::X0, Reg::X0, 1);
            a.b(lbl_lp);
            a.bind(lbl_nf);
            a.mov_imm64(Reg::X0, u64::MAX);
            a.bind(lbl_found);
            if ty.results.first() == Some(&ValType::I32) {
                a.uxtw(Reg::X0, Reg::X0);
            }
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_find_pair") => {
            if ty.params.len() == 4 {
                zext_param(&mut a, Reg::X3, 3);
                a.mov_r(true, Reg::X4, Reg::X3);
                if ty.params.get(2) == Some(&ValType::I32) {
                    a.sxtw(Reg::X2, Reg::X2);
                }
                a.mov_r(true, Reg::X3, Reg::X2);
                zext_param(&mut a, Reg::X1, 1);
                a.mov_r(true, Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
                zext_param(&mut a, Reg::X2, 2);
                if ty.params.get(3) == Some(&ValType::I32) {
                    a.sxtw(Reg::X3, Reg::X3);
                }
                zext_param(&mut a, Reg::X4, 4);
            }
            let lbl_oob = a.new_label();
            let lbl_nf = a.new_label();
            let lbl_lp = a.new_label();
            let lbl_step = a.new_label();
            let lbl_found = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.mov_imm32(Reg::X5, 256);
            emit_check_range(&mut a, Reg::X2, Reg::X5, lbl_oob);
            emit_check_range(&mut a, Reg::X4, Reg::X5, lbl_oob);
            a.cmp_imm(true, Reg::X3, 0);
            a.b_cond(Cond::Lt, lbl_oob);
            a.cmp_r(true, Reg::X3, Reg::X1);
            a.b_cond(Cond::Hs, lbl_nf);
            a.sub_r(true, Reg::X1, Reg::X1, Reg::X3); // limit > 0
            a.add_r(true, Reg::X5, MEM_BASE_REG, Reg::X0); // text1
            a.add_r(true, Reg::X6, Reg::X5, Reg::X3); // text2 = text1 + dist
            a.add_r(true, Reg::X7, MEM_BASE_REG, Reg::X2); // first_tbl
            a.add_r(true, Reg::X9, MEM_BASE_REG, Reg::X4); // second_tbl
            a.movz(true, Reg::X0, 0, 0);
            a.bind(lbl_lp);
            a.ldrb_reg(Reg::X10, Reg::X5, Reg::X0, false);
            a.ldrb_reg(Reg::X11, Reg::X7, Reg::X10, false);
            a.cbz(false, Reg::X11, lbl_step);
            a.ldrb_reg(Reg::X10, Reg::X6, Reg::X0, false);
            a.ldrb_reg(Reg::X11, Reg::X9, Reg::X10, false);
            a.cbnz(false, Reg::X11, lbl_found);
            a.bind(lbl_step);
            a.add_imm(true, Reg::X0, Reg::X0, 1);
            a.cmp_r(true, Reg::X0, Reg::X1);
            a.b_cond(Cond::Lo, lbl_lp);
            a.bind(lbl_nf);
            a.mov_imm64(Reg::X0, u64::MAX);
            a.bind(lbl_found);
            if ty.results.first() == Some(&ValType::I32) {
                a.uxtw(Reg::X0, Reg::X0);
            }
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_resource_dir") => {
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "system") => {
            a.mov_imm64(Reg::X0, u64::MAX);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "bench_barrier") => {
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("env", "gs_os_flush_stdout" | "bench_sink" | "emscripten_notify_memory_growth") => {
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        _ => return None,
    }
    Some(a)
}
