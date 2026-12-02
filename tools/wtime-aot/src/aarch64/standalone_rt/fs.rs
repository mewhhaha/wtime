//! Standalone AArch64 filesystem policy helper (`HELPER_STANDALONE_FS`),
//! reserve-and-copy helper (`HELPER_STANDALONE_RESERVE_COPY`), and `env::*`
//! filesystem import trampolines.

use wtime_types::{FuncType, ValType};

use crate::x64::ir::Ty;
use crate::x64::module::X64Module;
use crate::x64::standalone_rt::{
    POLICY_OFF_CWD_BUF, POLICY_OFF_CWD_LEN, POLICY_OFF_DIR_COUNT, POLICY_OFF_DIR_FDS,
    POLICY_OFF_DIR_PATH_LENS, POLICY_OFF_DIR_PATHS, POLICY_OFF_OPEN_HOW, POLICY_OFF_SCRATCH_PATH,
    POLICY_OFF_STAT_BUF,
};
use crate::x64::{
    HELPER_STANDALONE_FS, HELPER_STANDALONE_RESERVE_COPY, OFF_EXEC_OUTPUT_LIMIT,
    OFF_EXEC_POLICY_PTR, OFF_EXEC_RESERVING, OFF_EXEC_WRITTEN, TRAP_HOST,
};

use super::super::asm::{A64Asm, A64RelocTarget, Cond, Reg};
use super::super::lower::{CTX_REG, MEM_BASE_REG, SGP1, SGP3, emit_load_off, emit_store_off};
use super::{
    A64_STAT_OFF_MODE, A64_STAT_OFF_SIZE, AT_FDCWD, AT_REMOVEDIR, FS_OPEN_DIR_PARENT,
    FS_OPEN_FILE_PARENT, FS_OPEN_PATH, O_APPEND, O_CLOEXEC, O_CREAT, O_DIRECTORY_A64,
    O_NOFOLLOW_A64, O_PATH, O_RDONLY, O_TRUNC, O_WRONLY, RESOLVE_BENEATH, SYS_CLOSE, SYS_FSTAT,
    SYS_GETCWD, SYS_MKDIRAT, SYS_MMAP, SYS_MUNMAP, SYS_OPENAT2, SYS_READ, SYS_READLINKAT,
    SYS_RENAMEAT, SYS_UNLINKAT, emit_check_range, emit_proc_fd_path, emit_syscall, emit_write_all,
};

fn emit_realpath(a: &mut A64Asm) {
    let oob = a.new_label();
    let deny = a.new_label();
    let leave = a.new_label();
    emit_check_range(a, Reg::X0, Reg::X1, oob);
    emit_check_range(a, Reg::X2, Reg::X3, oob);
    a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -112);
    a.str_uimm(true, Reg::X2, Reg::SP, 16);
    a.str_uimm(true, Reg::X3, Reg::SP, 24);
    a.mov_imm32(Reg::X2, FS_OPEN_PATH);
    a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
    a.cbnz(false, SGP1, leave);
    a.cmp_imm(true, Reg::X0, 0);
    a.b_cond(Cond::Lt, deny);
    a.str_uimm(true, Reg::X0, Reg::SP, 32);
    // The descriptor is already opened beneath a filesystem grant.
    emit_proc_fd_path(a, 48, 112);
    a.mov_imm64(Reg::X0, AT_FDCWD);
    a.add_imm(true, Reg::X1, Reg::SP, 48);
    a.ldr_uimm(true, Reg::X2, Reg::SP, 16);
    a.add_r(true, Reg::X2, MEM_BASE_REG, Reg::X2);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
    emit_syscall(a, SYS_READLINKAT);
    a.str_uimm(true, Reg::X0, Reg::SP, 40);
    a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
    emit_syscall(a, SYS_CLOSE);
    a.ldr_uimm(true, Reg::X0, Reg::SP, 40);
    a.cmp_imm(true, Reg::X0, 1);
    a.b_cond(Cond::Lt, deny);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 24);
    a.cmp_r(true, Reg::X0, Reg::X3);
    a.b_cond(Cond::Hs, deny);
    a.movz(false, SGP1, 0, 0);
    a.b(leave);
    a.bind(deny);
    a.mov_imm64(Reg::X0, u64::MAX);
    a.movz(false, SGP1, 0, 0);
    a.bind(leave);
    a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 112);
    a.ret();
    a.bind(oob);
    a.mov_imm32(SGP1, u32::from(TRAP_HOST));
    a.ret();
}

pub(super) fn try_emit_import(mname: &str, fname: &str, ty: &FuncType) -> Option<A64Asm> {
    let mut a = A64Asm::new();
    let zext_param = |a: &mut A64Asm, reg: Reg, idx: usize| {
        if ty.params.get(idx) == Some(&ValType::I32) {
            a.uxtw(reg, reg);
        }
    };

    match (mname, fname) {
        ("env", "gs_os_file_exists") | ("env", "gs_os_is_dir") => {
            let mode = if fname == "gs_os_file_exists" {
                0u32
            } else {
                1u32
            };
            if ty.params.len() == 1 {
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
            }
            let lbl_oob = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -16);
            a.mov_imm32(Reg::X2, mode);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 16);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_make_dir") => {
            if ty.params.len() == 1 {
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
            }
            let lbl_oob = a.new_label();
            let lbl_done = a.new_label();
            let lbl_retry = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -48);
            a.str_uimm(true, Reg::X0, Reg::SP, 16);
            a.str_uimm(true, Reg::X1, Reg::SP, 24);
            a.mov_imm32(Reg::X2, 1);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(true, Reg::X0, lbl_done);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 24);
            a.mov_imm32(Reg::X2, FS_OPEN_DIR_PARENT);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(false, SGP1, lbl_done);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_retry);
            a.str_uimm(true, Reg::X0, Reg::SP, 32);
            a.mov_r(true, Reg::X1, Reg::X2);
            a.mov_imm32(Reg::X2, 0o777);
            emit_syscall(&mut a, SYS_MKDIRAT);
            a.mov_r(true, Reg::X9, Reg::X0);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            emit_syscall(&mut a, SYS_CLOSE);
            a.mov_imm32(Reg::X0, 1);
            a.movz(false, SGP1, 0, 0);
            a.cbz(true, Reg::X9, lbl_done);
            a.bind(lbl_retry);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 24);
            a.mov_imm32(Reg::X2, 1);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.bind(lbl_done);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 48);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_remove_file" | "gs_os_remove_dir") => {
            let is_dir = fname == "gs_os_remove_dir";
            if ty.params.len() == 1 {
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
            }
            let lbl_oob = a.new_label();
            let lbl_deny = a.new_label();
            let lbl_done = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -32);
            a.mov_imm32(
                Reg::X2,
                if is_dir {
                    FS_OPEN_DIR_PARENT
                } else {
                    FS_OPEN_FILE_PARENT
                },
            );
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(false, SGP1, lbl_done);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_deny);
            a.str_uimm(true, Reg::X0, Reg::SP, 16);
            a.mov_r(true, Reg::X1, Reg::X2);
            a.mov_imm32(Reg::X2, if is_dir { AT_REMOVEDIR } else { 0 });
            emit_syscall(&mut a, SYS_UNLINKAT);
            a.mov_r(true, Reg::X9, Reg::X0);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            emit_syscall(&mut a, SYS_CLOSE);
            a.cmp_imm(true, Reg::X9, 0);
            a.mov_imm32(Reg::X1, 1);
            a.csel(true, Reg::X0, Reg::X1, Reg::XZR, Cond::Eq);
            a.movz(false, SGP1, 0, 0);
            a.b(lbl_done);
            a.bind(lbl_deny);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.bind(lbl_done);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 32);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_realpath") => {
            if ty.params.len() == 2 {
                a.lsr_imm(true, Reg::X3, Reg::X1, 32);
                a.uxtw(Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
                zext_param(&mut a, Reg::X2, 2);
                zext_param(&mut a, Reg::X3, 3);
            }
            emit_realpath(&mut a);
        }
        ("env", "gs_os_rename_file") => {
            if ty.params.len() == 2 {
                a.lsr_imm(true, Reg::X3, Reg::X1, 32);
                a.uxtw(Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
                zext_param(&mut a, Reg::X2, 2);
                zext_param(&mut a, Reg::X3, 3);
            }
            let lbl_oob = a.new_label();
            let lbl_deny = a.new_label();
            let lbl_close_from = a.new_label();
            let lbl_trap_from = a.new_label();
            let lbl_done = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            emit_check_range(&mut a, Reg::X2, Reg::X3, lbl_oob);
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -320);
            a.str_uimm(true, Reg::X2, Reg::SP, 16);
            a.str_uimm(true, Reg::X3, Reg::SP, 24);
            a.mov_imm32(Reg::X2, FS_OPEN_FILE_PARENT);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(false, SGP1, lbl_done);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_deny);
            a.str_uimm(true, Reg::X0, Reg::SP, 32); // from_parent_fd
            a.add_imm(true, Reg::X3, Reg::SP, 48); // from_base buf
            a.movz(true, Reg::X4, 0, 0);
            let lbl_cp = a.new_label();
            let lbl_cp_done = a.new_label();
            a.bind(lbl_cp);
            a.ldrb_reg(Reg::X5, Reg::X2, Reg::X4, false);
            a.strb_reg(Reg::X5, Reg::X3, Reg::X4, false);
            a.cbz(false, Reg::X5, lbl_cp_done);
            a.add_imm(true, Reg::X4, Reg::X4, 1);
            a.cmp_imm(true, Reg::X4, 256);
            a.b_cond(Cond::Hs, lbl_close_from);
            a.b(lbl_cp);
            a.bind(lbl_cp_done);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 24);
            a.mov_imm32(Reg::X2, FS_OPEN_FILE_PARENT);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(false, SGP1, lbl_trap_from);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_close_from);
            a.str_uimm(true, Reg::X0, Reg::SP, 40); // to_parent_fd
            a.mov_r(true, Reg::X3, Reg::X2); // newpath
            a.mov_r(true, Reg::X2, Reg::X0); // newdirfd
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32); // olddirfd
            a.add_imm(true, Reg::X1, Reg::SP, 48); // oldpath
            emit_syscall(&mut a, SYS_RENAMEAT);
            a.mov_r(true, Reg::X9, Reg::X0);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 40);
            emit_syscall(&mut a, SYS_CLOSE);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            emit_syscall(&mut a, SYS_CLOSE);
            a.cmp_imm(true, Reg::X9, 0);
            a.mov_imm32(Reg::X1, 1);
            a.csel(true, Reg::X0, Reg::X1, Reg::XZR, Cond::Eq);
            a.movz(false, SGP1, 0, 0);
            a.b(lbl_done);
            a.bind(lbl_trap_from);
            a.mov_r(false, Reg::X12, SGP1);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            emit_syscall(&mut a, SYS_CLOSE);
            a.mov_r(false, SGP1, Reg::X12);
            a.b(lbl_done);
            a.bind(lbl_close_from);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            emit_syscall(&mut a, SYS_CLOSE);
            a.bind(lbl_deny);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.bind(lbl_done);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 320);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "getcwd") => {
            zext_param(&mut a, Reg::X0, 0);
            zext_param(&mut a, Reg::X1, 1);
            let lbl_fail = a.new_label();
            let lbl_oob = a.new_label();
            a.cbz(true, Reg::X0, lbl_fail);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X2),
                None,
                CTX_REG,
                OFF_EXEC_POLICY_PTR,
                SGP3,
            );
            a.cbz(true, Reg::X2, lbl_fail);
            a.ldr_uimm(true, Reg::X2, Reg::X2, POLICY_OFF_DIR_COUNT as u32);
            a.cbz(true, Reg::X2, lbl_fail);
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            a.mov_r(true, Reg::X9, Reg::X0);
            a.add_r(true, Reg::X0, MEM_BASE_REG, Reg::X0);
            emit_syscall(&mut a, SYS_GETCWD);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Le, lbl_fail);
            a.mov_r(true, Reg::X0, Reg::X9);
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
        ("env", "gs_os_read_file") => {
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
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            // Frame: 224B: [SP+0]=FP/LR, [SP+16]=control, [SP+24]=fd, [SP+32]=buf, [SP+40]=cap, [SP+48]=total, [SP+64..192]=stat
            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -224);
            let lbl_ret0 = a.new_label();
            let lbl_close_ret0 = a.new_label();
            let lbl_unmap_ret0 = a.new_label();
            let lbl_trap_ret = a.new_label();
            a.str_uimm(true, Reg::X2, Reg::SP, 16);
            a.mov_imm32(Reg::X2, 2); // open_read
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(false, SGP1, lbl_trap_ret);
            // Re-entrancy guard check
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X3),
                None,
                CTX_REG,
                OFF_EXEC_RESERVING,
                SGP3,
            );
            let lbl_not_res = a.new_label();
            a.cbz(true, Reg::X3, lbl_not_res);
            let lbl_skip_cl = a.new_label();
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_skip_cl);
            emit_syscall(&mut a, SYS_CLOSE);
            a.bind(lbl_skip_cl);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.b(lbl_trap_ret);

            a.bind(lbl_not_res);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_ret0);
            a.str_uimm(true, Reg::X0, Reg::SP, 24); // fd
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            emit_syscall(&mut a, SYS_FSTAT);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_close_ret0);
            a.ldr_uimm(false, Reg::X2, Reg::SP, (64 + A64_STAT_OFF_MODE) as u32);
            a.mov_imm32(Reg::X3, 0xf000);
            a.and_r(false, Reg::X2, Reg::X2, Reg::X3);
            a.mov_imm32(Reg::X3, 0x4000);
            a.cmp_r(false, Reg::X2, Reg::X3);
            a.b_cond(Cond::Eq, lbl_close_ret0);
            a.ldr_uimm(true, Reg::X4, Reg::SP, (64 + A64_STAT_OFF_SIZE) as u32);
            a.cmp_imm(true, Reg::X4, 0);
            a.b_cond(Cond::Lt, lbl_close_ret0);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X5),
                None,
                CTX_REG,
                OFF_EXEC_OUTPUT_LIMIT,
                SGP3,
            );
            a.cmp_r(true, Reg::X4, Reg::X5);
            a.b_cond(Cond::Hi, lbl_close_ret0);
            let lbl_nonempty = a.new_label();
            a.cbnz(true, Reg::X4, lbl_nonempty);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 24);
            emit_syscall(&mut a, SYS_CLOSE);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.add_imm(true, Reg::X1, Reg::SP, 64);
            a.movz(true, Reg::X2, 0, 0);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.mov_imm32(Reg::X0, 1);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 224);
            a.ret();

            a.bind(lbl_nonempty);
            a.add_imm_lsl12(true, Reg::X4, Reg::X4, 1); // +4096
            a.mov_imm64(Reg::X5, !4095u64);
            a.and_r(true, Reg::X4, Reg::X4, Reg::X5);
            a.str_uimm(true, Reg::X4, Reg::SP, 40); // cap
            a.movz(true, Reg::X0, 0, 0);
            a.mov_r(true, Reg::X1, Reg::X4);
            a.mov_imm32(Reg::X2, 3);
            a.mov_imm32(Reg::X3, 0x22);
            a.mov_imm64(Reg::X4, u64::MAX);
            a.movz(true, Reg::X5, 0, 0);
            emit_syscall(&mut a, SYS_MMAP);
            a.mov_imm64(Reg::X4, (-4095i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X4);
            a.b_cond(Cond::Hs, lbl_close_ret0);
            a.str_uimm(true, Reg::X0, Reg::SP, 32); // buf
            a.str_uimm(true, Reg::XZR, Reg::SP, 48); // total

            let lbl_rlp = a.new_label();
            let lbl_reof = a.new_label();
            a.bind(lbl_rlp);
            a.ldr_uimm(true, Reg::X9, Reg::SP, 48);
            a.ldr_uimm(true, Reg::X2, Reg::SP, 40);
            a.subs_r(true, Reg::X2, Reg::X2, Reg::X9);
            a.b_cond(Cond::Ls, lbl_unmap_ret0);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 32);
            a.add_r(true, Reg::X1, Reg::X1, Reg::X9);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 24);
            emit_syscall(&mut a, SYS_READ);
            a.mov_imm64(Reg::X3, (-4i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X3);
            a.b_cond(Cond::Eq, lbl_rlp);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_unmap_ret0);
            a.cbz(true, Reg::X0, lbl_reof);
            a.ldr_uimm(true, Reg::X9, Reg::SP, 48);
            a.add_r(true, Reg::X9, Reg::X9, Reg::X0);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X5),
                None,
                CTX_REG,
                OFF_EXEC_OUTPUT_LIMIT,
                SGP3,
            );
            a.cmp_r(true, Reg::X9, Reg::X5);
            a.b_cond(Cond::Hi, lbl_unmap_ret0);
            a.str_uimm(true, Reg::X9, Reg::SP, 48);
            a.b(lbl_rlp);

            a.bind(lbl_reof);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 24);
            emit_syscall(&mut a, SYS_CLOSE);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 16);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 32);
            a.ldr_uimm(true, Reg::X2, Reg::SP, 48);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_RESERVE_COPY));
            a.mov_r(false, Reg::X12, SGP1); // save trap code
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 40);
            emit_syscall(&mut a, SYS_MUNMAP);
            a.mov_r(false, SGP1, Reg::X12);
            a.mov_imm32(Reg::X0, 1);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 224);
            a.ret();

            a.bind(lbl_unmap_ret0);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            a.ldr_uimm(true, Reg::X1, Reg::SP, 40);
            emit_syscall(&mut a, SYS_MUNMAP);
            a.bind(lbl_close_ret0);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 24);
            emit_syscall(&mut a, SYS_CLOSE);
            a.bind(lbl_ret0);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.bind(lbl_trap_ret);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 224);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        ("env", "gs_os_write_file") | ("env", "gs_os_append_file") => {
            let mode = if fname == "gs_os_write_file" {
                3u32
            } else {
                4u32
            };
            if ty.params.len() == 2 {
                a.lsr_imm(true, Reg::X3, Reg::X1, 32);
                a.uxtw(Reg::X2, Reg::X1);
                a.lsr_imm(true, Reg::X1, Reg::X0, 32);
                a.uxtw(Reg::X0, Reg::X0);
            } else {
                zext_param(&mut a, Reg::X0, 0);
                zext_param(&mut a, Reg::X1, 1);
                zext_param(&mut a, Reg::X2, 2);
                zext_param(&mut a, Reg::X3, 3);
            }
            let lbl_oob = a.new_label();
            let lbl_ret0 = a.new_label();
            let lbl_trap_ret = a.new_label();
            emit_check_range(&mut a, Reg::X0, Reg::X1, lbl_oob);
            emit_check_range(&mut a, Reg::X2, Reg::X3, lbl_oob);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                OFF_EXEC_WRITTEN,
                SGP3,
            );
            a.adds_r(true, Reg::X4, Reg::X4, Reg::X3);
            a.b_cond(Cond::Hs, lbl_oob);
            emit_load_off(
                &mut a,
                Ty::I64,
                Some(Reg::X5),
                None,
                CTX_REG,
                OFF_EXEC_OUTPUT_LIMIT,
                SGP3,
            );
            a.cmp_r(true, Reg::X4, Reg::X5);
            a.b_cond(Cond::Hi, lbl_oob);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                OFF_EXEC_WRITTEN,
                SGP3,
            );

            a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -48);
            a.str_uimm(true, Reg::X2, Reg::SP, 16);
            a.str_uimm(true, Reg::X3, Reg::SP, 24);
            a.mov_imm32(Reg::X2, mode);
            a.bl_reloc(A64RelocTarget::Helper(HELPER_STANDALONE_FS));
            a.cbnz(false, SGP1, lbl_trap_ret);
            a.cmp_imm(true, Reg::X0, 0);
            a.b_cond(Cond::Lt, lbl_ret0);
            a.str_uimm(true, Reg::X0, Reg::SP, 32); // fd
            a.mov_r(true, Reg::X14, Reg::X0);
            a.ldr_uimm(true, Reg::X12, Reg::SP, 16);
            a.add_r(true, Reg::X12, MEM_BASE_REG, Reg::X12);
            a.ldr_uimm(true, Reg::X13, Reg::SP, 24);
            emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
            a.ldr_uimm(true, Reg::X0, Reg::SP, 32);
            emit_syscall(&mut a, SYS_CLOSE);
            a.cmp_imm(true, Reg::X13, 0);
            a.mov_imm32(Reg::X1, 1);
            a.csel(true, Reg::X0, Reg::X1, Reg::XZR, Cond::Eq);
            a.movz(false, SGP1, 0, 0);
            a.b(lbl_trap_ret);

            a.bind(lbl_ret0);
            a.movz(true, Reg::X0, 0, 0);
            a.movz(false, SGP1, 0, 0);
            a.bind(lbl_trap_ret);
            a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 48);
            a.ret();
            a.bind(lbl_oob);
            a.mov_imm32(SGP1, u32::from(TRAP_HOST));
            a.ret();
        }
        _ => return None,
    }
    Some(a)
}

/// Emits `HELPER_STANDALONE_RESERVE_COPY` on AArch64.
/// ABI: `X0 = control`, `X1 = host_src_ptr`, `X2 = byte_len` -> `SGP1 (W16) = 0 | trap`.
pub fn emit_a64_helper_standalone_reserve_copy(module: &X64Module) -> Result<A64Asm, String> {
    let mut a = A64Asm::new();
    let Some((reserve_fi, is_i64)) = module.standalone_goose_reserve else {
        a.mov_imm32(SGP1, u32::from(TRAP_HOST));
        a.ret();
        return Ok(a);
    };
    a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -32);
    a.stp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    let lbl_trap_host = a.new_label();
    let lbl_ret = a.new_label();
    emit_load_off(
        &mut a,
        Ty::I64,
        Some(Reg::X3),
        None,
        CTX_REG,
        OFF_EXEC_RESERVING,
        SGP3,
    );
    a.cbnz(true, Reg::X3, lbl_trap_host);
    a.mov_imm32(Reg::X3, 1);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X3),
        None,
        CTX_REG,
        OFF_EXEC_RESERVING,
        SGP3,
    );
    a.mov_r(true, Reg::X19, Reg::X1); // host_src
    a.mov_r(true, Reg::X20, Reg::X2); // byte_len
    a.mov_r(true, Reg::X1, Reg::X2);
    if !is_i64 {
        a.uxtw(Reg::X0, Reg::X0);
        a.uxtw(Reg::X1, Reg::X1);
    }
    a.bl_reloc(A64RelocTarget::Func(reserve_fi));
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::XZR),
        None,
        CTX_REG,
        OFF_EXEC_RESERVING,
        SGP3,
    );
    a.cbnz(false, SGP1, lbl_ret);
    if !is_i64 {
        a.uxtw(Reg::X0, Reg::X0);
    }
    emit_check_range(&mut a, Reg::X0, Reg::X20, lbl_trap_host);
    a.add_r(true, Reg::X4, MEM_BASE_REG, Reg::X0);
    let lbl_ql = a.new_label();
    let lbl_bl = a.new_label();
    let lbl_done = a.new_label();
    a.bind(lbl_ql);
    a.cmp_imm(true, Reg::X20, 8);
    a.b_cond(Cond::Lo, lbl_bl);
    a.ldr_uimm(true, Reg::X5, Reg::X19, 0);
    a.str_uimm(true, Reg::X5, Reg::X4, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 8);
    a.add_imm(true, Reg::X4, Reg::X4, 8);
    a.sub_imm(true, Reg::X20, Reg::X20, 8);
    a.b(lbl_ql);
    a.bind(lbl_bl);
    a.cbz(true, Reg::X20, lbl_done);
    a.ldrb_uimm(Reg::X5, Reg::X19, 0);
    a.strb_uimm(Reg::X5, Reg::X4, 0);
    a.add_imm(true, Reg::X19, Reg::X19, 1);
    a.add_imm(true, Reg::X4, Reg::X4, 1);
    a.sub_imm(true, Reg::X20, Reg::X20, 1);
    a.b(lbl_bl);
    a.bind(lbl_done);
    a.movz(false, SGP1, 0, 0);
    a.b(lbl_ret);
    a.bind(lbl_trap_host);
    a.mov_imm32(SGP1, u32::from(TRAP_HOST));
    a.bind(lbl_ret);
    a.ldp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 32);
    a.ret();
    a.finish()?;
    Ok(a)
}

/// Emits `HELPER_STANDALONE_FS` on AArch64 matching `x64::standalone_rt::emit_helper_standalone_fs`.
/// ABI: `X0 = path_off` (bounds-checked), `X1 = path_len`, `X2 = mode (0..=4)`
/// -> `X0 = 0/1 or fd/-1`, `SGP1 (W16) = 0 | TRAP_HOST`.
pub fn emit_a64_helper_standalone_fs() -> Result<A64Asm, String> {
    let mut a = A64Asm::new();
    let dot_off = a.add_local_rodata(1, b".\0");
    // Frame 112B: [SP+0]=FP/LR, [SP+16]=X19/X20, [SP+32]=X21/X22, [SP+48]=X23/X24, [SP+64]=mode, [SP+72]=norm_len, [SP+80]=split_at, [SP+88]=basename
    a.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -112);
    a.stp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    a.stp_x(Reg::X21, Reg::X22, Reg::SP, 32);
    a.stp_x(Reg::X23, Reg::X24, Reg::SP, 48);
    a.str_uimm(true, Reg::X2, Reg::SP, 64); // mode
    a.add_r(true, Reg::X19, MEM_BASE_REG, Reg::X0); // path_host
    a.mov_r(true, Reg::X20, Reg::X1); // path_len

    let lbl_deny = a.new_label();
    let lbl_trap_nul = a.new_label();
    let lbl_ret_ok = a.new_label();

    // 1. Embedded NUL scan.
    a.movz(true, Reg::X3, 0, 0);
    let lbl_nul_lp = a.new_label();
    let lbl_nul_ok = a.new_label();
    a.bind(lbl_nul_lp);
    a.cmp_r(true, Reg::X3, Reg::X20);
    a.b_cond(Cond::Hs, lbl_nul_ok);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X3, false);
    a.cbz(false, Reg::X4, lbl_trap_nul);
    a.add_imm(true, Reg::X3, Reg::X3, 1);
    a.b(lbl_nul_lp);
    a.bind(lbl_nul_ok);

    // 2. Policy & non-empty check.
    emit_load_off(
        &mut a,
        Ty::I64,
        Some(Reg::X21),
        None,
        CTX_REG,
        OFF_EXEC_POLICY_PTR,
        SGP3,
    );
    a.cbz(true, Reg::X21, lbl_deny);
    a.ldr_uimm(true, Reg::X3, Reg::X21, POLICY_OFF_DIR_COUNT as u32);
    a.cbz(true, Reg::X3, lbl_deny);
    a.cbz(true, Reg::X20, lbl_deny);

    // 3. Trailing '/' or '/.' check.
    let lbl_trail_ok = a.new_label();
    let lbl_is_trail = a.new_label();
    a.sub_imm(true, Reg::X3, Reg::X20, 1);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X3, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'/'));
    a.b_cond(Cond::Eq, lbl_is_trail);
    a.cmp_imm(false, Reg::X4, u16::from(b'.'));
    a.b_cond(Cond::Ne, lbl_trail_ok);
    a.cmp_imm(true, Reg::X20, 2);
    a.b_cond(Cond::Lo, lbl_trail_ok);
    a.sub_imm(true, Reg::X3, Reg::X20, 2);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X3, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_trail_ok);
    a.bind(lbl_is_trail);
    a.ldr_uimm(true, Reg::X4, Reg::SP, 64);
    a.cbz(true, Reg::X4, lbl_deny);
    a.cmp_imm(true, Reg::X4, 3);
    a.b_cond(Cond::Eq, lbl_deny);
    a.cmp_imm(true, Reg::X4, 4);
    a.b_cond(Cond::Eq, lbl_deny);
    a.cmp_imm(true, Reg::X4, FS_OPEN_FILE_PARENT as u16);
    a.b_cond(Cond::Eq, lbl_deny);
    a.bind(lbl_trail_ok);

    // 4. Lexical normalization into `X22 = policy + POLICY_OFF_SCRATCH_PATH`; X23 = out_len; X24 = src_idx.
    a.mov_imm64(Reg::X22, POLICY_OFF_SCRATCH_PATH as u64);
    a.add_r(true, Reg::X22, Reg::X21, Reg::X22);
    a.movz(true, Reg::X23, 0, 0);
    a.movz(true, Reg::X24, 0, 0);
    let lbl_abs = a.new_label();
    a.ldrb_uimm(Reg::X4, Reg::X19, 0);
    a.cmp_imm(false, Reg::X4, u16::from(b'/'));
    a.b_cond(Cond::Eq, lbl_abs);
    a.ldr_uimm(true, Reg::X23, Reg::X21, POLICY_OFF_CWD_LEN as u32);
    a.cbz(true, Reg::X23, lbl_deny);
    a.cmp_imm(true, Reg::X23, 4095);
    a.b_cond(Cond::Hs, lbl_deny);
    a.add_imm(true, Reg::X3, Reg::X21, POLICY_OFF_CWD_BUF as u16);
    a.movz(true, Reg::X4, 0, 0);
    let lbl_cp_cwd = a.new_label();
    a.bind(lbl_cp_cwd);
    a.ldrb_reg(Reg::X5, Reg::X3, Reg::X4, false);
    a.strb_reg(Reg::X5, Reg::X22, Reg::X4, false);
    a.add_imm(true, Reg::X4, Reg::X4, 1);
    a.cmp_r(true, Reg::X4, Reg::X23);
    a.b_cond(Cond::Lo, lbl_cp_cwd);
    let lbl_cwd_nt = a.new_label();
    a.cmp_imm(true, Reg::X23, 1);
    a.b_cond(Cond::Le, lbl_cwd_nt);
    a.sub_imm(true, Reg::X4, Reg::X23, 1);
    a.ldrb_reg(Reg::X5, Reg::X22, Reg::X4, false);
    a.cmp_imm(false, Reg::X5, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_cwd_nt);
    a.mov_r(true, Reg::X23, Reg::X4);
    a.bind(lbl_cwd_nt);

    a.bind(lbl_abs);
    let lbl_clp = a.new_label();
    let lbl_ssl = a.new_label();
    let lbl_sc = a.new_label();
    let lbl_sclp = a.new_label();
    let lbl_scdn = a.new_label();
    let lbl_ndone = a.new_label();
    a.bind(lbl_clp);
    a.bind(lbl_ssl);
    a.cmp_r(true, Reg::X24, Reg::X20);
    a.b_cond(Cond::Hs, lbl_ndone);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X24, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_sc);
    a.add_imm(true, Reg::X24, Reg::X24, 1);
    a.b(lbl_ssl);

    a.bind(lbl_sc);
    a.mov_r(true, Reg::X3, Reg::X24); // comp_start
    a.bind(lbl_sclp);
    a.cmp_r(true, Reg::X24, Reg::X20);
    a.b_cond(Cond::Hs, lbl_scdn);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X24, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'/'));
    a.b_cond(Cond::Eq, lbl_scdn);
    a.add_imm(true, Reg::X24, Reg::X24, 1);
    a.b(lbl_sclp);

    a.bind(lbl_scdn);
    a.sub_r(true, Reg::X5, Reg::X24, Reg::X3); // clen
    let lbl_nd1 = a.new_label();
    a.cmp_imm(true, Reg::X5, 1);
    a.b_cond(Cond::Ne, lbl_nd1);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X3, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'.'));
    a.b_cond(Cond::Eq, lbl_clp);
    a.bind(lbl_nd1);
    let lbl_nd2 = a.new_label();
    a.cmp_imm(true, Reg::X5, 2);
    a.b_cond(Cond::Ne, lbl_nd2);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X3, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'.'));
    a.b_cond(Cond::Ne, lbl_nd2);
    a.add_imm(true, Reg::X6, Reg::X3, 1);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X6, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'.'));
    a.b_cond(Cond::Eq, lbl_deny);
    a.bind(lbl_nd2);

    let lbl_put_sep = a.new_label();
    let lbl_no_sep = a.new_label();
    a.cbz(true, Reg::X23, lbl_put_sep);
    a.sub_imm(true, Reg::X6, Reg::X23, 1);
    a.ldrb_reg(Reg::X4, Reg::X22, Reg::X6, false);
    a.cmp_imm(false, Reg::X4, u16::from(b'/'));
    a.b_cond(Cond::Eq, lbl_no_sep);
    a.bind(lbl_put_sep);
    a.cmp_imm(true, Reg::X23, 4094);
    a.b_cond(Cond::Hs, lbl_deny);
    a.mov_imm32(Reg::X4, u32::from(b'/'));
    a.strb_reg(Reg::X4, Reg::X22, Reg::X23, false);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.bind(lbl_no_sep);

    a.add_r(true, Reg::X6, Reg::X23, Reg::X5);
    a.cmp_imm(true, Reg::X6, 4095);
    a.b_cond(Cond::Hs, lbl_deny);
    let lbl_cpc = a.new_label();
    a.bind(lbl_cpc);
    a.ldrb_reg(Reg::X4, Reg::X19, Reg::X3, false);
    a.strb_reg(Reg::X4, Reg::X22, Reg::X23, false);
    a.add_imm(true, Reg::X3, Reg::X3, 1);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.sub_imm(true, Reg::X5, Reg::X5, 1);
    a.cbnz(true, Reg::X5, lbl_cpc);
    a.b(lbl_clp);

    a.bind(lbl_ndone);
    let lbl_nre = a.new_label();
    a.cbnz(true, Reg::X23, lbl_nre);
    a.mov_imm32(Reg::X4, u32::from(b'/'));
    a.strb_uimm(Reg::X4, Reg::X22, 0);
    a.mov_imm32(Reg::X23, 1);
    a.bind(lbl_nre);
    a.strb_reg(Reg::XZR, Reg::X22, Reg::X23, false);
    a.str_uimm(true, Reg::X23, Reg::SP, 72); // norm_len

    // 5. Loop di (X24) = 0..dir_count.
    a.movz(true, Reg::X24, 0, 0);
    let lbl_dlp = a.new_label();
    let lbl_dnext = a.new_label();
    let lbl_dmatch = a.new_label();
    a.bind(lbl_dlp);
    a.ldr_uimm(true, Reg::X3, Reg::X21, POLICY_OFF_DIR_COUNT as u32);
    a.cmp_r(true, Reg::X24, Reg::X3);
    a.b_cond(Cond::Hs, lbl_deny);
    a.mov_imm32(Reg::X3, POLICY_OFF_DIR_PATH_LENS as u32);
    a.add_r(true, Reg::X3, Reg::X21, Reg::X3);
    a.ldr_reg_scaled(true, Reg::X4, Reg::X3, Reg::X24, false); // dlen
    a.mov_imm64(Reg::X5, POLICY_OFF_DIR_PATHS as u64);
    a.add_r(true, Reg::X5, Reg::X21, Reg::X5);
    a.add_r_lsl(true, Reg::X5, Reg::X5, Reg::X24, 10); // dpath
    a.ldr_uimm(true, Reg::X23, Reg::SP, 72); // norm_len

    let lbl_nrd = a.new_label();
    a.cmp_imm(true, Reg::X4, 1);
    a.b_cond(Cond::Ne, lbl_nrd);
    a.ldrb_uimm(Reg::X6, Reg::X5, 0);
    a.cmp_imm(false, Reg::X6, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_nrd);
    let lbl_rsub = a.new_label();
    a.cmp_imm(true, Reg::X23, 1);
    a.b_cond(Cond::Hi, lbl_rsub);
    a.adr_reloc(Reg::X1, A64RelocTarget::LocalRodata(dot_off));
    a.b(lbl_dmatch);
    a.bind(lbl_rsub);
    a.add_imm(true, Reg::X1, Reg::X22, 1);
    a.b(lbl_dmatch);

    a.bind(lbl_nrd);
    a.cmp_r(true, Reg::X23, Reg::X4);
    a.b_cond(Cond::Lo, lbl_dnext);
    a.movz(true, Reg::X6, 0, 0);
    let lbl_plp = a.new_label();
    let lbl_peq = a.new_label();
    a.bind(lbl_plp);
    a.cmp_r(true, Reg::X6, Reg::X4);
    a.b_cond(Cond::Hs, lbl_peq);
    a.ldrb_reg(Reg::X7, Reg::X22, Reg::X6, false);
    a.ldrb_reg(Reg::X9, Reg::X5, Reg::X6, false);
    a.cmp_r(false, Reg::X7, Reg::X9);
    a.b_cond(Cond::Ne, lbl_dnext);
    a.add_imm(true, Reg::X6, Reg::X6, 1);
    a.b(lbl_plp);
    a.bind(lbl_peq);
    let lbl_psub = a.new_label();
    a.cmp_r(true, Reg::X23, Reg::X4);
    a.b_cond(Cond::Hi, lbl_psub);
    a.adr_reloc(Reg::X1, A64RelocTarget::LocalRodata(dot_off));
    a.b(lbl_dmatch);
    a.bind(lbl_psub);
    a.ldrb_reg(Reg::X7, Reg::X22, Reg::X4, false);
    a.cmp_imm(false, Reg::X7, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_dnext);
    a.add_r(true, Reg::X1, Reg::X22, Reg::X4);
    a.add_imm(true, Reg::X1, Reg::X1, 1);

    a.bind(lbl_dmatch);
    // Build open_how at X2 + 0 = X21 + POLICY_OFF_OPEN_HOW
    a.str_uimm(true, Reg::XZR, Reg::SP, 80); // split_at = 0
    a.str_uimm(true, Reg::XZR, Reg::SP, 88); // basename = 0
    a.mov_imm64(Reg::X2, POLICY_OFF_OPEN_HOW as u64);
    a.add_r(true, Reg::X2, Reg::X21, Reg::X2);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 64);
    let lbl_m2 = a.new_label();
    let lbl_m3 = a.new_label();
    let lbl_m4 = a.new_label();
    let lbl_parent = a.new_label();
    let lbl_hr = a.new_label();
    let lbl_mpath = a.new_label();
    a.cmp_imm(true, Reg::X3, FS_OPEN_PATH as u16);
    a.b_cond(Cond::Eq, lbl_mpath);
    a.cmp_imm(true, Reg::X3, FS_OPEN_FILE_PARENT as u16);
    a.b_cond(Cond::Hs, lbl_parent);
    a.cmp_imm(true, Reg::X3, 2);
    a.b_cond(Cond::Eq, lbl_m2);
    a.cmp_imm(true, Reg::X3, 3);
    a.b_cond(Cond::Eq, lbl_m3);
    a.cmp_imm(true, Reg::X3, 4);
    a.b_cond(Cond::Eq, lbl_m4);
    a.bind(lbl_mpath);
    a.mov_imm64(Reg::X4, u64::from(O_PATH | O_CLOEXEC));
    a.movz(true, Reg::X5, 0, 0);
    a.b(lbl_hr);
    a.bind(lbl_m2);
    a.mov_imm64(Reg::X4, u64::from(O_RDONLY | O_CLOEXEC));
    a.movz(true, Reg::X5, 0, 0);
    a.b(lbl_hr);
    a.bind(lbl_m3);
    a.mov_imm64(
        Reg::X4,
        u64::from(O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW_A64 | O_CLOEXEC),
    );
    a.mov_imm32(Reg::X5, 0o644);
    a.b(lbl_hr);
    a.bind(lbl_m4);
    a.mov_imm64(
        Reg::X4,
        u64::from(O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW_A64 | O_CLOEXEC),
    );
    a.mov_imm32(Reg::X5, 0o644);
    a.b(lbl_hr);

    a.bind(lbl_parent);
    // Reject mutating the grant root itself; otherwise split parent + basename.
    a.adr_reloc(Reg::X4, A64RelocTarget::LocalRodata(dot_off));
    a.cmp_r(true, Reg::X1, Reg::X4);
    a.b_cond(Cond::Eq, lbl_dnext);
    let lbl_sp_scan = a.new_label();
    let lbl_sp_next = a.new_label();
    let lbl_sp_split = a.new_label();
    let lbl_sp_leaf = a.new_label();
    let lbl_sp_done = a.new_label();
    a.mov_r(true, Reg::X4, Reg::X1);
    a.movz(true, Reg::X5, 0, 0); // last '/' ptr
    a.bind(lbl_sp_scan);
    a.ldrb_uimm(Reg::X6, Reg::X4, 0);
    a.cbz(false, Reg::X6, lbl_sp_split);
    a.cmp_imm(false, Reg::X6, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_sp_next);
    a.mov_r(true, Reg::X5, Reg::X4);
    a.bind(lbl_sp_next);
    a.add_imm(true, Reg::X4, Reg::X4, 1);
    a.b(lbl_sp_scan);
    a.bind(lbl_sp_split);
    a.cbz(true, Reg::X5, lbl_sp_leaf);
    a.strb_uimm(Reg::XZR, Reg::X5, 0);
    a.str_uimm(true, Reg::X5, Reg::SP, 80); // split_at
    a.add_imm(true, Reg::X6, Reg::X5, 1);
    a.str_uimm(true, Reg::X6, Reg::SP, 88); // basename
    a.b(lbl_sp_done);
    a.bind(lbl_sp_leaf);
    a.str_uimm(true, Reg::X1, Reg::SP, 88);
    a.adr_reloc(Reg::X1, A64RelocTarget::LocalRodata(dot_off));
    a.bind(lbl_sp_done);
    a.mov_imm64(Reg::X4, u64::from(O_PATH | O_DIRECTORY_A64 | O_CLOEXEC));
    a.movz(true, Reg::X5, 0, 0);

    a.bind(lbl_hr);
    a.str_uimm(true, Reg::X4, Reg::X2, 0);
    a.str_uimm(true, Reg::X5, Reg::X2, 8);
    a.mov_imm64(Reg::X6, RESOLVE_BENEATH);
    a.str_uimm(true, Reg::X6, Reg::X2, 16);
    // RESOLVE_BENEATH can return EAGAIN if a concurrent rename races with
    // traversal through a symlink containing "..". Retry with the same policy.
    let lbl_open = a.new_label();
    let lbl_open_done = a.new_label();
    a.mov_imm32(Reg::X7, 8);
    a.mov_imm64(Reg::X6, (-11i64) as u64); // -EAGAIN
    a.bind(lbl_open);
    a.mov_imm32(Reg::X3, POLICY_OFF_DIR_FDS as u32);
    a.add_r(true, Reg::X3, Reg::X21, Reg::X3);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X3, Reg::X24, false);
    // X1 = rel_path, X2 = &open_how
    a.mov_imm32(Reg::X3, 24);
    emit_syscall(&mut a, SYS_OPENAT2);
    a.cmp_r(true, Reg::X0, Reg::X6);
    a.b_cond(Cond::Ne, lbl_open_done);
    a.sub_imm(false, Reg::X7, Reg::X7, 1);
    a.cbnz(false, Reg::X7, lbl_open);
    a.bind(lbl_open_done);
    let lbl_no_restore = a.new_label();
    a.ldr_uimm(true, Reg::X4, Reg::SP, 80);
    a.cbz(true, Reg::X4, lbl_no_restore);
    a.mov_imm32(Reg::X5, u32::from(b'/'));
    a.strb_uimm(Reg::X5, Reg::X4, 0);
    a.bind(lbl_no_restore);
    a.ldr_uimm(true, Reg::X2, Reg::SP, 88); // basename
    a.cmp_imm(true, Reg::X0, 0);
    a.b_cond(Cond::Lt, lbl_dnext);

    a.ldr_uimm(true, Reg::X3, Reg::SP, 64);
    a.cmp_imm(true, Reg::X3, 2);
    a.b_cond(Cond::Hs, lbl_ret_ok);

    // mode 0/1: fstat(fd, &stat_buf), close(fd), test S_IFREG / S_IFDIR
    a.mov_r(true, Reg::X19, Reg::X0); // fd
    a.mov_imm64(Reg::X1, POLICY_OFF_STAT_BUF as u64);
    a.add_r(true, Reg::X1, Reg::X21, Reg::X1);
    emit_syscall(&mut a, SYS_FSTAT);
    a.mov_r(true, Reg::X20, Reg::X0);
    a.mov_r(true, Reg::X0, Reg::X19);
    emit_syscall(&mut a, SYS_CLOSE);
    a.cmp_imm(true, Reg::X20, 0);
    a.b_cond(Cond::Lt, lbl_deny);
    a.mov_imm64(Reg::X1, (POLICY_OFF_STAT_BUF + A64_STAT_OFF_MODE) as u64);
    a.add_r(true, Reg::X1, Reg::X21, Reg::X1);
    a.ldr_uimm(false, Reg::X0, Reg::X1, 0);
    a.mov_imm32(Reg::X2, 0xf000);
    a.and_r(false, Reg::X0, Reg::X0, Reg::X2);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 64);
    let lbl_wdir = a.new_label();
    let lbl_syes = a.new_label();
    a.cbnz(true, Reg::X3, lbl_wdir);
    a.mov_imm32(Reg::X2, 0x8000);
    a.cmp_r(false, Reg::X0, Reg::X2);
    a.b_cond(Cond::Eq, lbl_syes);
    a.b(lbl_deny);
    a.bind(lbl_wdir);
    a.mov_imm32(Reg::X2, 0x4000);
    a.cmp_r(false, Reg::X0, Reg::X2);
    a.b_cond(Cond::Ne, lbl_deny);
    a.bind(lbl_syes);
    a.mov_imm32(Reg::X0, 1);
    a.b(lbl_ret_ok);

    a.bind(lbl_dnext);
    a.add_imm(true, Reg::X24, Reg::X24, 1);
    a.b(lbl_dlp);

    a.bind(lbl_trap_nul);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 64);
    a.cmp_imm(true, Reg::X3, 2);
    a.b_cond(Cond::Lo, lbl_deny);
    a.mov_imm32(SGP1, u32::from(TRAP_HOST));
    let lbl_ep = a.new_label();
    a.b(lbl_ep);

    a.bind(lbl_deny);
    a.ldr_uimm(true, Reg::X3, Reg::SP, 64);
    a.movz(true, Reg::X0, 0, 0);
    a.mov_imm64(Reg::X4, u64::MAX);
    a.cmp_imm(true, Reg::X3, 2);
    a.csel(true, Reg::X0, Reg::X4, Reg::X0, Cond::Hs);

    a.bind(lbl_ret_ok);
    a.movz(false, SGP1, 0, 0);
    a.bind(lbl_ep);
    a.ldp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    a.ldp_x(Reg::X21, Reg::X22, Reg::SP, 32);
    a.ldp_x(Reg::X23, Reg::X24, Reg::SP, 48);
    a.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 112);
    a.ret();

    a.finish()?;
    Ok(a)
}
