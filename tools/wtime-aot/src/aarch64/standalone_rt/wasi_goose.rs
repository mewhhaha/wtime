//! Standalone AArch64 direct-syscall import trampolines for
//! `wasi_snapshot_preview1::*` and `goose::*`.

use wtime_types::{FuncType, ValType};

use crate::x64::ir::Ty;
use crate::x64::{
    HELPER_GOOSE_FMT_FLOAT, OFF_EXEC_ARGC, OFF_EXEC_ARGV, OFF_EXEC_CLOCK_ORIGIN,
    OFF_EXEC_EXIT_CODE, TRAP_EXIT, TRAP_HOST,
};

use super::super::asm::{A64Asm, A64RelocTarget, Cond, Reg, VReg};
use super::super::lower::{CTX_REG, MEM_BASE_REG, SGP1, SGP3, emit_load_off, emit_store_off};
use super::{
    CLOCK_MONOTONIC, CLOCK_REALTIME, SYS_READ, SYS_WRITE, emit_check_clock_policy,
    emit_check_range, emit_clock_ns, emit_coarsen_clock_ns, emit_fmt_u64_to_buf, emit_syscall,
    emit_write_all,
};

pub(super) fn try_emit_import(
    mname: &str,
    fname: &str,
    ty: &FuncType,
    is_mem64: bool,
) -> Option<A64Asm> {
    let mut a = A64Asm::new();
    let zext_param = |a: &mut A64Asm, reg: Reg, idx: usize| {
        if ty.params.get(idx) == Some(&ValType::I32) {
            a.uxtw(reg, reg);
        }
    };

    match (mname, fname) {
        ("wasi_snapshot_preview1", "proc_exit") | ("goose", "exit") => {
            if ty.params.first() == Some(&ValType::I32) {
                a.sxtw(Reg::X0, Reg::X0);
            }
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X0),
                None,
                CTX_REG,
                OFF_EXEC_EXIT_CODE,
                SGP3,
            );
            a.mov_imm32(SGP1, u32::from(TRAP_EXIT));
            a.ret();
        }
        ("goose", "newline") => {
            let nl = a.add_local_rodata(1, b"\n");
            a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(nl));
            a.mov_imm32(Reg::X13, 1);
            a.mov_imm32(Reg::X14, 1);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("goose", "print_bool") => {
            let s_true = a.add_local_rodata(1, b"true");
            let s_false = a.add_local_rodata(1, b"false");
            let lbl_false = a.new_label();
            let lbl_go = a.new_label();
            a.cbz(ty.params.first() == Some(&ValType::I64), Reg::X0, lbl_false);
            a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(s_true));
            a.mov_imm32(Reg::X13, 4);
            a.b(lbl_go);
            a.bind(lbl_false);
            a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(s_false));
            a.mov_imm32(Reg::X13, 5);
            a.bind(lbl_go);
            a.mov_imm32(Reg::X14, 1);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("goose", "print_u64") => {
            zext_param(&mut a, Reg::X0, 0);
            a.sub_imm(true, Reg::SP, Reg::SP, 48);
            emit_fmt_u64_to_buf(&mut a, Reg::X0, 32); // X4 = ptr, X5 = len
            a.mov_imm32(Reg::X14, 1);
            emit_write_all(&mut a, Reg::X14, Reg::X4, Reg::X5);
            a.add_imm(true, Reg::SP, Reg::SP, 48);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("goose", "print_i64") => {
            if ty.params.first() == Some(&ValType::I32) {
                a.sxtw(Reg::X0, Reg::X0);
            }
            a.sub_imm(true, Reg::SP, Reg::SP, 48);
            let lbl_pos = a.new_label();
            let lbl_wr = a.new_label();
            a.mov_r(true, Reg::X12, Reg::X0); // save sign
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Ge, lbl_pos);
            a.neg_r(true, Reg::X0, Reg::X0);
            a.bind(lbl_pos);
            emit_fmt_u64_to_buf(&mut a, Reg::X0, 32); // X4 = ptr, X5 = len
            a.cmp_imm(true, Reg::X12, 0);
            a.b_cond(Cond::Ge, lbl_wr);
            a.sub_imm(true, Reg::X4, Reg::X4, 1);
            a.mov_imm32(Reg::X3, u32::from(b'-'));
            a.strb_uimm(Reg::X3, Reg::X4, 0);
            a.add_imm(true, Reg::X5, Reg::X5, 1);
            a.bind(lbl_wr);
            a.mov_imm32(Reg::X14, 1);
            emit_write_all(&mut a, Reg::X14, Reg::X4, Reg::X5);
            a.add_imm(true, Reg::SP, Reg::SP, 48);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("goose", "print_f64") | ("goose", "print_f32") => {
            let is_f64 = fname == "print_f64";
            if is_f64 && ty.params.first() == Some(&ValType::F32) {
                a.fcvt_d_s(VReg::V0, VReg::V0);
            } else if !is_f64 && ty.params.first() == Some(&ValType::F64) {
                a.fcvt_s_d(VReg::V0, VReg::V0);
            }
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -64);
            a.add_imm(true, Reg::X0, Reg::SP, 16);
            a.mov_imm32(Reg::X1, u32::from(is_f64));
            a.bl_reloc(A64RelocTarget::Helper(HELPER_GOOSE_FMT_FLOAT));
            a.add_imm(true, Reg::X12, Reg::SP, 16);
            a.mov_r(true, Reg::X13, Reg::X0);
            a.mov_imm32(Reg::X14, 1);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 64);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("goose", "format_f64") | ("goose", "format_f32") => {
            let is_f64 = fname == "format_f64";
            zext_param(&mut a, Reg::X0, 0);
            if is_f64 && ty.params.get(1) == Some(&ValType::F32) {
                a.fcvt_d_s(VReg::V0, VReg::V0);
            } else if !is_f64 && ty.params.get(1) == Some(&ValType::F64) {
                a.fcvt_s_d(VReg::V0, VReg::V0);
            }
            let lbl_oob = a.new_label();
            a.mov_imm32(Reg::X1, 32);
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -16);
            a.add_r(true, Reg::X0, MEM_BASE_REG, Reg::X0);
            a.mov_imm32(Reg::X1, u32::from(is_f64));
            a.bl_reloc(A64RelocTarget::Helper(HELPER_GOOSE_FMT_FLOAT));
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 16);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("goose", "write") => {
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            let lbl_oob = a.new_label();
            let lbl_ok = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.cbz(true, Reg::X1, lbl_ok);
            a.add_r(true, Reg::X12, MEM_BASE_REG, Reg::X0);
            a.mov_r(true, Reg::X13, Reg::X1);
            a.mov_imm32(Reg::X14, 1);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.bind(lbl_ok);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("goose", "abort") => {
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            a.sub_imm(true, Reg::SP, Reg::SP, 64);
            a.str_uimm(true, Reg::X0, Reg::SP, 0);
            a.str_uimm(true, Reg::X1, Reg::SP, 8);
            a.str_uimm(true, Reg::X2, Reg::SP, 16);
            let b1 = b"goose runtime error: ";
            let b2 = b" (line ";
            let b3 = b")\n";
            let p1 = a.add_local_rodata(1, b1);
            let p2 = a.add_local_rodata(1, b2);
            let p3 = a.add_local_rodata(1, b3);
            a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(p1));
            a.mov_imm32(Reg::X13, b1.len() as u32);
            a.mov_imm32(Reg::X14, 2);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            let lbl_skip_msg = a.new_label();
            a.ldr_uimm(true, Reg::X0, Reg::SP, 0);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 8);
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_skip_msg);
            a.cbz(true, Reg::X1, lbl_skip_msg);
            a.add_r(true, Reg::X12, MEM_BASE_REG, Reg::X0);
            a.mov_r(true, Reg::X13, Reg::X1);
            a.mov_imm32(Reg::X14, 2);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.bind(lbl_skip_msg);
            a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(p2));
            a.mov_imm32(Reg::X13, b2.len() as u32);
            a.mov_imm32(Reg::X14, 2);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            emit_fmt_u64_to_buf(&mut a, Reg::X0, 64);
            a.mov_imm32(Reg::X14, 2);
            emit_write_all(&mut a, Reg::X14, Reg::X4, Reg::X5);
            a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(p3));
            a.mov_imm32(Reg::X13, b3.len() as u32);
            a.mov_imm32(Reg::X14, 2);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.add_imm(true, Reg::SP, Reg::SP, 64);
            a.mov_imm32(Reg::X3, 1);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X3),
                None,
                CTX_REG,
                OFF_EXEC_EXIT_CODE,
                SGP3,
            );
            a.mov_imm32(SGP1, u32::from(TRAP_EXIT));
            a.ret();
        }
        ("wasi_snapshot_preview1", "fd_close") => {
            let lbl_bad = a.new_label();
            a.cmp_imm(false, Reg::X0, 2);
            a.b_cond(Cond::Hi, lbl_bad);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_bad);
            a.mov_imm32(Reg::X0, 8);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "fd_seek") => {
            let lbl_bad = a.new_label();
            a.cmp_imm(false, Reg::X0, 2);
            a.b_cond(Cond::Hi, lbl_bad);
            a.mov_imm32(Reg::X0, 70);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_bad);
            a.mov_imm32(Reg::X0, 8);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "environ_sizes_get") => {
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            let lbl_oob = a.new_label();
            let w: u32 = if is_mem64 { 8 } else { 4 };
            a.mov_imm32(Reg::X2, w);
            emit_check_range(&mut a, Reg::X0, Reg::X2, lbl_oob);
            emit_check_range(&mut a, Reg::X1, Reg::X2, lbl_oob);
            a.add_r(true, Reg::X3, MEM_BASE_REG, Reg::X0);
            a.str_uimm(is_mem64, Reg::XZR, Reg::X3, 0);
            a.add_r(true, Reg::X3, MEM_BASE_REG, Reg::X1);
            a.str_uimm(is_mem64, Reg::XZR, Reg::X3, 0);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(Reg::X0, 21);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "environ_get") => {
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "args_sizes_get") => {
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            let lbl_oob = a.new_label();
            let w: u32 = if is_mem64 { 8 } else { 4 };
            a.mov_imm32(Reg::X2, w);
            emit_check_range(&mut a, Reg::X0, Reg::X2, lbl_oob);
            emit_check_range(&mut a, Reg::X1, Reg::X2, lbl_oob);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X3),
                None,
                CTX_REG,
                OFF_EXEC_ARGC,
                SGP3,
            );
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                OFF_EXEC_ARGV,
                SGP3,
            );
            a.movz(true, Reg::X5, 0, 0); // total_bytes
            a.movz(true, Reg::X6, 0, 0); // idx
            let lbl_outer = a.new_label();
            let lbl_inner = a.new_label();
            let lbl_done = a.new_label();
            a.bind(lbl_outer);
            a.cmp_r(true, Reg::X6, Reg::X3);
            a.b_cond(Cond::Hs, lbl_done);
            a.lsl_imm(true, Reg::X7, Reg::X6, 3);
            a.add_r(true, Reg::X7, Reg::X4, Reg::X7);
            a.ldr_uimm(true, Reg::X7, Reg::X7, 0);
            a.bind(lbl_inner);
            a.ldrb_uimm(Reg::X9, Reg::X7, 0);
            a.add_imm(true, Reg::X7, Reg::X7, 1);
            a.add_imm(true, Reg::X5, Reg::X5, 1);
            a.cbnz(false, Reg::X9, lbl_inner);
            a.add_imm(true, Reg::X6, Reg::X6, 1);
            a.b(lbl_outer);
            a.bind(lbl_done);
            a.add_r(true, Reg::X7, MEM_BASE_REG, Reg::X0);
            a.str_uimm(is_mem64, Reg::X3, Reg::X7, 0);
            a.add_r(true, Reg::X7, MEM_BASE_REG, Reg::X1);
            a.str_uimm(is_mem64, Reg::X5, Reg::X7, 0);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(Reg::X0, 21);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "args_get") => {
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            let lbl_oob = a.new_label();
            let lbl_outer = a.new_label();
            let lbl_inner = a.new_label();
            let lbl_done = a.new_label();
            let w: u16 = if is_mem64 { 8 } else { 4 };
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X3),
                None,
                CTX_REG,
                OFF_EXEC_ARGC,
                SGP3,
            );
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                OFF_EXEC_ARGV,
                SGP3,
            );
            a.lsl_imm(true, Reg::X2, Reg::X3, if is_mem64 { 3 } else { 2 });
            emit_check_range(&mut a, Reg::X0, Reg::X2, lbl_oob);
            a.movz(true, Reg::X5, 0, 0); // i = 0
            a.bind(lbl_outer);
            a.cmp_r(true, Reg::X5, Reg::X3);
            a.b_cond(Cond::Hs, lbl_done);
            a.add_r(true, Reg::X6, MEM_BASE_REG, Reg::X0);
            a.str_uimm(is_mem64, Reg::X1, Reg::X6, 0);
            a.add_imm(true, Reg::X0, Reg::X0, w);
            a.lsl_imm(true, Reg::X6, Reg::X5, 3);
            a.add_r(true, Reg::X6, Reg::X4, Reg::X6);
            a.ldr_uimm(true, Reg::X6, Reg::X6, 0); // host char*
            a.bind(lbl_inner);
            a.mov_imm32(Reg::X2, 1);
            emit_check_range(&mut a, Reg::X1, Reg::X2, lbl_oob);
            a.ldrb_uimm(Reg::X7, Reg::X6, 0);
            a.strb_reg(Reg::X7, MEM_BASE_REG, Reg::X1, false);
            a.add_imm(true, Reg::X6, Reg::X6, 1);
            a.add_imm(true, Reg::X1, Reg::X1, 1);
            a.cbnz(false, Reg::X7, lbl_inner);
            a.add_imm(true, Reg::X5, Reg::X5, 1);
            a.b(lbl_outer);
            a.bind(lbl_done);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(Reg::X0, 21);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "clock_time_get") => {
            let lbl_denied = a.new_label();
            emit_check_clock_policy(&mut a);
            a.b_cond(Cond::Eq, lbl_denied);
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X2, 2);
            let lbl_oob = a.new_label();
            let lbl_einval = a.new_label();
            let lbl_mono = a.new_label();
            let lbl_store = a.new_label();
            a.mov_imm32(Reg::X3, 8);
            emit_check_range(&mut a, Reg::X2, Reg::X3, lbl_oob);
            a.cmp_imm(false, Reg::X0, 1);
            a.b_cond(Cond::Hi, lbl_einval);
            a.sub_imm(true, Reg::SP, Reg::SP, 32);
            a.str_uimm(true, Reg::X2, Reg::SP, 16);
            a.cmp_imm(false, Reg::X0, 1);
            a.b_cond(Cond::Eq, lbl_mono);
            emit_clock_ns(&mut a, CLOCK_REALTIME, 0);
            a.b(lbl_store);
            a.bind(lbl_mono);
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
            a.bind(lbl_store);
            emit_coarsen_clock_ns(&mut a);
            a.ldr_uimm(true, Reg::X2, Reg::SP, 16);
            a.add_imm(true, Reg::SP, Reg::SP, 32);
            a.add_r(true, Reg::X3, MEM_BASE_REG, Reg::X2);
            a.str_uimm(true, Reg::X0, Reg::X3, 0);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_einval);
            a.mov_imm32(Reg::X0, 28);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(Reg::X0, 21);
            a.movz(false, SGP1, 0, 0);
            a.ret();
            a.bind(lbl_denied);
            a.mov_imm32(Reg::X0, 2); // EACCES
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        ("wasi_snapshot_preview1", "fd_write") | ("wasi_snapshot_preview1", "fd_read") => {
            let is_write = fname == "fd_write";
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            zext_param(&mut a, Reg::X2, 2);
            zext_param(&mut a, Reg::X3, 3);
            a.sub_imm(true, Reg::SP, Reg::SP, 48);
            a.str_uimm(true, Reg::X0, Reg::SP, 0); // fd
            a.str_uimm(true, Reg::X1, Reg::SP, 8); // iovs_off
            a.str_uimm(true, Reg::X2, Reg::SP, 16); // iovs_len
            a.str_uimm(true, Reg::X3, Reg::SP, 24); // n_out_off
            a.str_uimm(true, Reg::XZR, Reg::SP, 32); // total

            let lbl_ebadf = a.new_label();
            let lbl_efault = a.new_label();
            let lbl_loop = a.new_label();
            let lbl_next = a.new_label();
            let lbl_done = a.new_label();

            if is_write {
                a.cmp_imm(false, Reg::X0, 1);
                a.b_cond(Cond::Lo, lbl_ebadf);
                a.cmp_imm(false, Reg::X0, 2);
                a.b_cond(Cond::Hi, lbl_ebadf);
            } else {
                a.cbnz(false, Reg::X0, lbl_ebadf);
            }

            let ptr_w: u32 = if is_mem64 { 8 } else { 4 };
            let iov_sz: u32 = ptr_w * 2;
            a.mov_imm32(Reg::X4, ptr_w);
            emit_check_range(&mut a, Reg::X3, Reg::X4, lbl_efault);

            a.movz(true, Reg::X12, 0, 0); // i = 0
            a.ldr_uimm(true, Reg::X13, Reg::SP, 16); // iovs_len
            a.bind(lbl_loop);
            a.cmp_r(true, Reg::X12, Reg::X13);
            a.b_cond(Cond::Hs, lbl_done);
            a.lsl_imm(true, Reg::X4, Reg::X12, if is_mem64 { 4 } else { 3 });
            a.ldr_uimm(true, Reg::X5, Reg::SP, 8);
            a.adds_r(true, Reg::X4, Reg::X4, Reg::X5);
            a.b_cond(Cond::Hs, lbl_efault);
            a.mov_imm32(Reg::X5, iov_sz);
            emit_check_range(&mut a, Reg::X4, Reg::X5, lbl_efault);

            a.add_r(true, Reg::X5, MEM_BASE_REG, Reg::X4);
            a.ldr_uimm(is_mem64, Reg::X6, Reg::X5, 0); // buf_off
            a.ldr_uimm(is_mem64, Reg::X7, Reg::X5, ptr_w); // buf_len
            emit_check_range(&mut a, Reg::X6, Reg::X7, lbl_efault);
            a.cbz(true, Reg::X7, lbl_next);

            a.add_r(true, Reg::X9, MEM_BASE_REG, Reg::X6); // buf_ptr
            a.mov_r(true, Reg::X10, Reg::X7); // rem_len
            if is_write {
                let lbl_wlp = a.new_label();
                a.bind(lbl_wlp);
                a.cbz(true, Reg::X10, lbl_next);
                a.ldr_uimm(true, Reg::X0, Reg::SP, 0);
                a.mov_r(true, Reg::X1, Reg::X9);
                a.mov_r(true, Reg::X2, Reg::X10);
                emit_syscall(&mut a, SYS_WRITE);
                a.mov_imm64(Reg::X3, (-4i64) as u64);
                a.cmp_r(true, Reg::X0, Reg::X3);
                a.b_cond(Cond::Eq, lbl_wlp);
                a.cmp_imm(true, Reg::X0, 0);
                a.b_cond(Cond::Le, lbl_done);
                a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
                a.add_r(true, Reg::X3, Reg::X3, Reg::X0);
                a.str_uimm(true, Reg::X3, Reg::SP, 32);
                a.add_r(true, Reg::X9, Reg::X9, Reg::X0);
                a.sub_r(true, Reg::X10, Reg::X10, Reg::X0);
                a.b(lbl_wlp);
            } else {
                let lbl_rlp = a.new_label();
                a.bind(lbl_rlp);
                a.ldr_uimm(true, Reg::X0, Reg::SP, 0);
                a.mov_r(true, Reg::X1, Reg::X9);
                a.mov_r(true, Reg::X2, Reg::X10);
                emit_syscall(&mut a, SYS_READ);
                a.mov_imm64(Reg::X3, (-4i64) as u64);
                a.cmp_r(true, Reg::X0, Reg::X3);
                a.b_cond(Cond::Eq, lbl_rlp);
                a.cmp_imm(true, Reg::X0, 0);
                a.b_cond(Cond::Le, lbl_done);
                a.ldr_uimm(true, Reg::X3, Reg::SP, 32);
                a.add_r(true, Reg::X3, Reg::X3, Reg::X0);
                a.str_uimm(true, Reg::X3, Reg::SP, 32);
                a.b(lbl_done);
            }

            a.bind(lbl_next);
            a.add_imm(true, Reg::X12, Reg::X12, 1);
            a.b(lbl_loop);

            a.bind(lbl_done);
            a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
            a.ldr_uimm(true, Reg::X4, Reg::SP, 32);
            a.add_r(true, Reg::X5, MEM_BASE_REG, Reg::X3);
            a.str_uimm(is_mem64, Reg::X4, Reg::X5, 0);
            a.add_imm(true, Reg::SP, Reg::SP, 48);
            a.movz(false, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.ret();

            a.bind(lbl_ebadf);
            a.add_imm(true, Reg::SP, Reg::SP, 48);
            a.mov_imm32(Reg::X0, 8);
            a.movz(false, SGP1, 0, 0);
            a.ret();

            a.bind(lbl_efault);
            a.add_imm(true, Reg::SP, Reg::SP, 48);
            a.mov_imm32(Reg::X0, 21);
            a.movz(false, SGP1, 0, 0);
            a.ret();
        }
        _ => return None,
    }
    Some(a)
}
