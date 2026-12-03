//! Standalone Linux AArch64 `_start` entry point (`ET_EXEC`), host CLI flag
//! parsing, policy slab setup, guard-page SIGSEGV handler, and exit/trap handling.

use crate::x64::ir::Ty;
use crate::x64::module::X64Module;
use crate::x64::runtime::RuntimeTables;
use crate::x64::standalone_rt::{
    DEFAULT_OUTPUT_LIMIT, POLICY_MAX_DIRS, POLICY_MAX_ENV, POLICY_OFF_ALLOW_ALL_ENV,
    POLICY_OFF_CWD_BUF, POLICY_OFF_CWD_LEN, POLICY_OFF_DIR_COUNT, POLICY_OFF_DIR_FDS,
    POLICY_OFF_DIR_PATH_LENS, POLICY_OFF_DIR_PATHS, POLICY_OFF_ENV_COUNT, POLICY_OFF_ENV_PTRS,
    POLICY_SLAB_BYTES,
};
use crate::x64::{
    CtxLayout, EXN_SLAB_BYTES, GUEST_STACK_FLOOR_HEADROOM, GUEST_STACK_GUARD_BYTES,
    GUEST_STACK_TOTAL_BYTES, GUEST_STACK_USABLE_BYTES, HELPER_INITIALIZE, INTERNAL_EXN_SIGNAL,
    OFF_EXEC_ARGC, OFF_EXEC_ARGV, OFF_EXEC_CLOCK_ORIGIN, OFF_EXEC_CLOCK_QUANTUM, OFF_EXEC_ENVP,
    OFF_EXEC_EXIT_CODE, OFF_EXEC_MEM_LIMIT, OFF_EXEC_OUTPUT_LIMIT, OFF_EXEC_POLICY_PTR,
    OFF_EXEC_PROG_NAME, OFF_EXEC_TIMING_PATH, OFF_MEM_BASE, OFF_MEM_LEN, OFF_MEM_MAX_PAGES,
    OFF_MEM_RESERVE_BYTES, OFF_STACK_FLOOR, TRAP_EXIT,
};

use super::super::asm::{A64Asm, A64RelocTarget, Cond, Label, Reg};
use super::super::lower::{
    CTX_REG, MEM_BASE_REG, MEM_LEN_REG, SGP1, SGP3, emit_load_off, emit_store_off,
};
use super::{
    A64_GUARD_RESERVE_BYTES, AT_FDCWD, CLOCK_MONOTONIC, O_CLOEXEC, O_DIRECTORY_A64, O_RDONLY,
    SA_SIGINFO, SIGSEGV, SYS_EXIT_GROUP, SYS_GETCWD, SYS_MMAP, SYS_MPROTECT, SYS_OPENAT,
    SYS_READLINKAT, SYS_RT_SIGACTION, emit_check_clock_policy, emit_clock_ns, emit_proc_fd_path,
    emit_syscall, emit_write_all,
};

/// Compares NUL-terminated string in `X0` against constant ASCII bytes in local rodata.
/// Sets `W0 = 1` if equal, `0` otherwise. Clobbers `X0, X1, X2, X3, X4`.
fn emit_streq_const(a: &mut A64Asm, s: &[u8]) {
    let mut nul = Vec::with_capacity(s.len() + 1);
    nul.extend_from_slice(s);
    nul.push(0);
    let off = a.add_local_rodata(1, &nul);
    a.adr_reloc(Reg::X1, A64RelocTarget::LocalRodata(off));
    a.movz(true, Reg::X2, 0, 0);
    let lp = a.new_label();
    let no = a.new_label();
    let yes = a.new_label();
    let done = a.new_label();
    a.bind(lp);
    a.ldrb_reg(Reg::X3, Reg::X0, Reg::X2, false);
    a.ldrb_reg(Reg::X4, Reg::X1, Reg::X2, false);
    a.cmp_r(false, Reg::X3, Reg::X4);
    a.b_cond(Cond::Ne, no);
    a.cbz(false, Reg::X3, yes);
    a.add_imm(true, Reg::X2, Reg::X2, 1);
    a.b(lp);
    a.bind(yes);
    a.mov_imm32(Reg::X0, 1);
    a.b(done);
    a.bind(no);
    a.movz(false, Reg::X0, 0, 0);
    a.bind(done);
}

/// Parses a non-empty unsigned decimal NUL-terminated string at `X0` into `X0`.
/// Branches to `fail_usage` on empty input, non-digit characters, or `u64` overflow.
/// Clobbers `X0, X1, X2, X3, X4`.
fn emit_parse_u64(a: &mut A64Asm, fail_usage: Label) {
    a.mov_r(true, Reg::X1, Reg::X0);
    a.movz(true, Reg::X0, 0, 0);
    a.ldrb_uimm(Reg::X2, Reg::X1, 0);
    a.sub_imm(false, Reg::X2, Reg::X2, u16::from(b'0'));
    a.cmp_imm(false, Reg::X2, 10);
    a.b_cond(Cond::Hs, fail_usage);
    a.mov_imm32(Reg::X3, 10);
    let lp = a.new_label();
    let done = a.new_label();
    a.bind(lp);
    a.ldrb_uimm(Reg::X2, Reg::X1, 0);
    a.cbz(false, Reg::X2, done);
    a.sub_imm(false, Reg::X2, Reg::X2, u16::from(b'0'));
    a.cmp_imm(false, Reg::X2, 10);
    a.b_cond(Cond::Hs, fail_usage);
    a.umulh(Reg::X4, Reg::X0, Reg::X3);
    a.cbnz(true, Reg::X4, fail_usage);
    a.mul(true, Reg::X0, Reg::X0, Reg::X3);
    a.uxtw(Reg::X2, Reg::X2);
    a.adds_r(true, Reg::X0, Reg::X0, Reg::X2);
    a.b_cond(Cond::Hs, fail_usage);
    a.add_imm(true, Reg::X1, Reg::X1, 1);
    a.b(lp);
    a.bind(done);
}

/// Emits standalone Linux AArch64 `_start` entry point (`ET_EXEC`) with optional 8 GiB + 64 KiB
/// guard-page BCE (`layout.use_guard_pages`), host flag parsing (`--allow-files`, `--allow-env`,
/// `--output-limit`, `--memory-limit-pages`, `--timing-json`, `--no-clock`,
/// `--clock-coarsen-ns`, `--`), monotonic clock origin,
/// canonical trap message output, and `TRAP_EXIT` exit-code propagation.
pub fn emit_a64_standalone_start(
    module: &X64Module,
    layout: &CtxLayout,
    tables: &RuntimeTables,
) -> Result<A64Asm, String> {
    let mut a = A64Asm::new();
    let trap_exit = a.new_label();
    let fail_alloc = a.new_label();
    let fail_usage = a.new_label();
    let after_start = a.new_label();

    // Capture Linux AArch64 `_start` stack: `[SP] = argc`, `SP + 8 = argv`.
    a.ldr_uimm(true, Reg::X20, Reg::SP, 0); // argc
    a.add_imm(true, Reg::X21, Reg::SP, 8); // argv
    // envp = &argv[argc + 1] -> X22
    a.add_imm(true, Reg::X4, Reg::X20, 1);
    a.lsl_imm(true, Reg::X4, Reg::X4, 3);
    a.add_r(true, Reg::X22, Reg::X21, Reg::X4);

    // Allocate zeroed Ctx via mmap. The default clock quantum is zero (full resolution).
    a.movz(true, Reg::X0, 0, 0);
    a.mov_imm64(Reg::X1, layout.total_bytes as u64);
    a.mov_imm32(Reg::X2, 3); // PROT_READ | PROT_WRITE
    a.mov_imm32(Reg::X3, 0x22); // MAP_PRIVATE | MAP_ANONYMOUS
    a.mov_imm64(Reg::X4, u64::MAX);
    a.movz(true, Reg::X5, 0, 0);
    emit_syscall(&mut a, SYS_MMAP);
    a.mov_imm64(Reg::X4, (-4095i64) as u64);
    a.cmp_r(true, Reg::X0, Reg::X4);
    a.b_cond(Cond::Hs, fail_alloc);
    a.mov_r(true, CTX_REG, Reg::X0);

    // Allocate 8 MiB guest stack + 64 KiB PROT_NONE guard page (switch SP early so flag parsing has scratch).
    a.movz(true, Reg::X0, 0, 0);
    a.mov_imm64(Reg::X1, GUEST_STACK_TOTAL_BYTES as u64);
    a.movz(true, Reg::X2, 0, 0);
    a.mov_imm32(Reg::X3, 0x4022);
    a.mov_imm64(Reg::X4, u64::MAX);
    a.movz(true, Reg::X5, 0, 0);
    emit_syscall(&mut a, SYS_MMAP);
    a.mov_imm64(Reg::X4, (-4095i64) as u64);
    a.cmp_r(true, Reg::X0, Reg::X4);
    a.b_cond(Cond::Hs, fail_alloc);
    a.mov_r(true, Reg::X19, Reg::X0);
    a.mov_imm64(Reg::X1, GUEST_STACK_GUARD_BYTES as u64);
    a.add_r(true, Reg::X0, Reg::X19, Reg::X1);
    a.mov_imm64(Reg::X1, GUEST_STACK_USABLE_BYTES as u64);
    a.mov_imm32(Reg::X2, 3);
    emit_syscall(&mut a, SYS_MPROTECT);
    a.mov_imm64(Reg::X4, (-4095i64) as u64);
    a.cmp_r(true, Reg::X0, Reg::X4);
    a.b_cond(Cond::Hs, fail_alloc);
    a.mov_imm64(
        Reg::X4,
        (GUEST_STACK_GUARD_BYTES + GUEST_STACK_FLOOR_HEADROOM) as u64,
    );
    a.add_r(true, Reg::X4, Reg::X19, Reg::X4);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X4),
        None,
        CTX_REG,
        OFF_STACK_FLOOR,
        SGP3,
    );
    a.mov_imm64(Reg::X4, GUEST_STACK_TOTAL_BYTES as u64);
    a.add_r(true, Reg::X4, Reg::X19, Reg::X4);
    a.mov_r(true, Reg::SP, Reg::X4);
    a.sub_imm(true, Reg::SP, Reg::SP, 160);

    // Initialize default Ctx exec metadata.
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X22),
        None,
        CTX_REG,
        OFF_EXEC_ENVP,
        SGP3,
    );
    a.mov_imm64(Reg::X4, DEFAULT_OUTPUT_LIMIT);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X4),
        None,
        CTX_REG,
        OFF_EXEC_OUTPUT_LIMIT,
        SGP3,
    );
    let prog_fb = a.add_local_rodata(1, b"program\0");
    let lbl_have_p0 = a.new_label();
    let lbl_p0_done = a.new_label();
    a.cbnz(true, Reg::X20, lbl_have_p0);
    a.adr_reloc(Reg::X4, A64RelocTarget::LocalRodata(prog_fb));
    a.b(lbl_p0_done);
    a.bind(lbl_have_p0);
    a.ldr_uimm(true, Reg::X4, Reg::X21, 0);
    a.bind(lbl_p0_done);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X4),
        None,
        CTX_REG,
        OFF_EXEC_PROG_NAME,
        SGP3,
    );

    // Parse optional host CLI flags before `--` (X23 = idx = 1, X24 = policy_ptr = 0).
    let emit_ensure_policy = |a: &mut A64Asm| {
        let lbl_have = a.new_label();
        let lbl_cwd_lp = a.new_label();
        let lbl_cwd_done = a.new_label();
        a.cbnz(true, Reg::X24, lbl_have);
        a.movz(true, Reg::X0, 0, 0);
        a.mov_imm64(Reg::X1, POLICY_SLAB_BYTES);
        a.mov_imm32(Reg::X2, 3);
        a.mov_imm32(Reg::X3, 0x22);
        a.mov_imm64(Reg::X4, u64::MAX);
        a.movz(true, Reg::X5, 0, 0);
        emit_syscall(a, SYS_MMAP);
        a.mov_imm64(Reg::X4, (-4095i64) as u64);
        a.cmp_r(true, Reg::X0, Reg::X4);
        a.b_cond(Cond::Hs, fail_alloc);
        a.mov_r(true, Reg::X24, Reg::X0);
        emit_store_off(
            a,
            Ty::I64,
            Some(Reg::X24),
            None,
            CTX_REG,
            OFF_EXEC_POLICY_PTR,
            SGP3,
        );
        a.add_imm(true, Reg::X0, Reg::X24, POLICY_OFF_CWD_BUF as u16);
        a.mov_imm32(Reg::X1, 4096);
        emit_syscall(a, SYS_GETCWD);
        a.cmp_imm(true, Reg::X0, 1);
        a.b_cond(Cond::Lt, lbl_have);
        a.add_imm(true, Reg::X1, Reg::X24, POLICY_OFF_CWD_BUF as u16);
        a.movz(true, Reg::X2, 0, 0);
        a.bind(lbl_cwd_lp);
        a.ldrb_reg(Reg::X3, Reg::X1, Reg::X2, false);
        a.cbz(false, Reg::X3, lbl_cwd_done);
        a.add_imm(true, Reg::X2, Reg::X2, 1);
        a.cmp_imm(true, Reg::X2, 4095);
        a.b_cond(Cond::Lo, lbl_cwd_lp);
        a.bind(lbl_cwd_done);
        a.str_uimm(true, Reg::X2, Reg::X24, POLICY_OFF_CWD_LEN as u32);
        a.bind(lbl_have);
    };

    let lbl_arg_lp = a.new_label();
    let lbl_arg_rest = a.new_label();
    let lbl_arg_done = a.new_label();
    a.mov_imm32(Reg::X23, 1);
    a.movz(true, Reg::X24, 0, 0);
    a.bind(lbl_arg_lp);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, lbl_arg_rest);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--");
    let lbl_not_sep = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_sep);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.sub_r(true, Reg::X4, Reg::X20, Reg::X23);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X4),
        None,
        CTX_REG,
        OFF_EXEC_ARGC,
        SGP3,
    );
    a.lsl_imm(true, Reg::X5, Reg::X23, 3);
    a.add_r(true, Reg::X5, Reg::X21, Reg::X5);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X5),
        None,
        CTX_REG,
        OFF_EXEC_ARGV,
        SGP3,
    );
    a.b(lbl_arg_done);

    a.bind(lbl_not_sep);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--timing-json");
    let lbl_not_tj = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_tj);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, fail_usage);
    a.ldr_reg_scaled(true, Reg::X4, Reg::X21, Reg::X23, false);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X4),
        None,
        CTX_REG,
        OFF_EXEC_TIMING_PATH,
        SGP3,
    );
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.b(lbl_arg_lp);

    a.bind(lbl_not_tj);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--no-clock");
    let lbl_not_no_clock = a.new_label();
    let lbl_set_clock = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_no_clock);
    a.mov_imm64(Reg::X0, u64::MAX);
    a.b(lbl_set_clock);

    a.bind(lbl_not_no_clock);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--clock-coarsen-ns");
    let lbl_not_coarsen = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_coarsen);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, fail_usage);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_parse_u64(&mut a, fail_usage);
    a.cbz(true, Reg::X0, fail_usage);
    a.mov_imm64(Reg::X4, u64::MAX);
    a.cmp_r(true, Reg::X0, Reg::X4);
    a.b_cond(Cond::Eq, fail_usage);
    a.bind(lbl_set_clock);
    a.str_uimm(true, Reg::X0, CTX_REG, OFF_EXEC_CLOCK_QUANTUM as u32);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.b(lbl_arg_lp);

    a.bind(lbl_not_coarsen);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--memory-limit-pages");
    let lbl_not_ml = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_ml);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, fail_usage);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_parse_u64(&mut a, fail_usage);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X0),
        None,
        CTX_REG,
        OFF_EXEC_MEM_LIMIT,
        SGP3,
    );
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.b(lbl_arg_lp);

    a.bind(lbl_not_ml);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--output-limit");
    let lbl_not_ol = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_ol);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, fail_usage);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_parse_u64(&mut a, fail_usage);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X0),
        None,
        CTX_REG,
        OFF_EXEC_OUTPUT_LIMIT,
        SGP3,
    );
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.b(lbl_arg_lp);

    a.bind(lbl_not_ol);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--allow-files");
    let lbl_not_af = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_af);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, fail_usage);
    emit_ensure_policy(&mut a);
    a.ldr_uimm(true, Reg::X12, Reg::X24, POLICY_OFF_DIR_COUNT as u32);
    a.cmp_imm(true, Reg::X12, POLICY_MAX_DIRS as u16);
    a.b_cond(Cond::Hs, fail_usage);
    a.mov_imm64(Reg::X0, AT_FDCWD);
    a.ldr_reg_scaled(true, Reg::X1, Reg::X21, Reg::X23, false);
    a.mov_imm32(Reg::X2, O_RDONLY | O_DIRECTORY_A64 | O_CLOEXEC);
    a.movz(true, Reg::X3, 0, 0);
    emit_syscall(&mut a, SYS_OPENAT);
    a.cmp_imm(true, Reg::X0, 0);
    a.b_cond(Cond::Lt, fail_usage);
    a.mov_r(true, Reg::X19, Reg::X0); // dirfd
    emit_proc_fd_path(&mut a, 64, 144);
    // dst_buf = X24 + POLICY_OFF_DIR_PATHS + (dir_count << 10)
    a.ldr_uimm(true, Reg::X12, Reg::X24, POLICY_OFF_DIR_COUNT as u32);
    a.mov_imm64(Reg::X13, POLICY_OFF_DIR_PATHS as u64);
    a.add_r(true, Reg::X13, Reg::X24, Reg::X13);
    a.add_r_lsl(true, Reg::X13, Reg::X13, Reg::X12, 10);
    a.mov_imm64(Reg::X0, AT_FDCWD);
    a.add_imm(true, Reg::X1, Reg::SP, 64);
    a.mov_r(true, Reg::X2, Reg::X13);
    a.mov_imm32(Reg::X3, 1023);
    emit_syscall(&mut a, SYS_READLINKAT);
    a.cmp_imm(true, Reg::X0, 1);
    a.b_cond(Cond::Lt, fail_usage);
    // Reject truncated paths (readlinkat returning bufsiz == 1023 means path >= 1023 bytes).
    a.cmp_imm(true, Reg::X0, 1023);
    a.b_cond(Cond::Ge, fail_usage);
    let lbl_notrim = a.new_label();
    a.cmp_imm(true, Reg::X0, 1);
    a.b_cond(Cond::Le, lbl_notrim);
    a.sub_imm(true, Reg::X2, Reg::X0, 1);
    a.ldrb_reg(Reg::X3, Reg::X13, Reg::X2, false);
    a.cmp_imm(false, Reg::X3, u16::from(b'/'));
    a.b_cond(Cond::Ne, lbl_notrim);
    a.mov_r(true, Reg::X0, Reg::X2);
    a.bind(lbl_notrim);
    a.strb_reg(Reg::XZR, Reg::X13, Reg::X0, false);
    a.mov_imm32(Reg::X1, POLICY_OFF_DIR_FDS as u32);
    a.add_r(true, Reg::X1, Reg::X24, Reg::X1);
    a.str_reg_scaled(true, Reg::X19, Reg::X1, Reg::X12, false);
    a.mov_imm32(Reg::X1, POLICY_OFF_DIR_PATH_LENS as u32);
    a.add_r(true, Reg::X1, Reg::X24, Reg::X1);
    a.str_reg_scaled(true, Reg::X0, Reg::X1, Reg::X12, false);
    a.add_imm(true, Reg::X12, Reg::X12, 1);
    a.str_uimm(true, Reg::X12, Reg::X24, POLICY_OFF_DIR_COUNT as u32);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.b(lbl_arg_lp);

    a.bind(lbl_not_af);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"--allow-env");
    let lbl_not_ae = a.new_label();
    a.cbz(false, Reg::X0, lbl_not_ae);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.b_cond(Cond::Hs, fail_usage);
    emit_ensure_policy(&mut a);
    a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
    emit_streq_const(&mut a, b"*");
    let lbl_env_one = a.new_label();
    let lbl_env_done = a.new_label();
    a.cbz(false, Reg::X0, lbl_env_one);
    a.mov_imm32(Reg::X4, 1);
    a.str_uimm(true, Reg::X4, Reg::X24, POLICY_OFF_ALLOW_ALL_ENV as u32);
    a.b(lbl_env_done);
    a.bind(lbl_env_one);
    a.ldr_uimm(true, Reg::X4, Reg::X24, POLICY_OFF_ENV_COUNT as u32);
    a.cmp_imm(true, Reg::X4, POLICY_MAX_ENV as u16);
    a.b_cond(Cond::Hs, lbl_env_done);
    a.ldr_reg_scaled(true, Reg::X5, Reg::X21, Reg::X23, false);
    a.add_imm(true, Reg::X6, Reg::X24, POLICY_OFF_ENV_PTRS as u16);
    a.str_reg_scaled(true, Reg::X5, Reg::X6, Reg::X4, false);
    a.add_imm(true, Reg::X4, Reg::X4, 1);
    a.str_uimm(true, Reg::X4, Reg::X24, POLICY_OFF_ENV_COUNT as u32);
    a.bind(lbl_env_done);
    a.add_imm(true, Reg::X23, Reg::X23, 1);
    a.b(lbl_arg_lp);

    a.bind(lbl_not_ae);
    for flag in [b"--time-limit".as_slice(), b"--stack-limit-mib"] {
        a.ldr_reg_scaled(true, Reg::X0, Reg::X21, Reg::X23, false);
        emit_streq_const(&mut a, flag);
        let lbl_next = a.new_label();
        a.cbz(false, Reg::X0, lbl_next);
        a.add_imm(true, Reg::X23, Reg::X23, 2);
        a.b(lbl_arg_lp);
        a.bind(lbl_next);
    }

    a.bind(lbl_arg_rest);
    a.cmp_r(true, Reg::X23, Reg::X20);
    a.csel(true, Reg::X23, Reg::X20, Reg::X23, Cond::Hi);
    a.sub_r(true, Reg::X4, Reg::X20, Reg::X23);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X4),
        None,
        CTX_REG,
        OFF_EXEC_ARGC,
        SGP3,
    );
    a.lsl_imm(true, Reg::X5, Reg::X23, 3);
    a.add_r(true, Reg::X5, Reg::X21, Reg::X5);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X5),
        None,
        CTX_REG,
        OFF_EXEC_ARGV,
        SGP3,
    );
    a.bind(lbl_arg_done);

    // Record the monotonic clock origin if guest clocks or timing JSON need it.
    let lbl_record_origin = a.new_label();
    let lbl_skip_origin = a.new_label();
    emit_check_clock_policy(&mut a);
    a.b_cond(Cond::Ne, lbl_record_origin);
    a.ldr_uimm(true, Reg::X0, CTX_REG, OFF_EXEC_TIMING_PATH as u32);
    a.cbz(true, Reg::X0, lbl_skip_origin);
    a.bind(lbl_record_origin);
    emit_clock_ns(&mut a, CLOCK_MONOTONIC, 0);
    emit_store_off(
        &mut a,
        Ty::I64,
        Some(Reg::X0),
        None,
        CTX_REG,
        OFF_EXEC_CLOCK_ORIGIN,
        SGP3,
    );
    a.bind(lbl_skip_origin);

    // Reserve & commit linear memory (8 GiB + 64 KiB PROT_NONE guard region for standalone memory32,
    // or clamped memory64 limit).
    a.movz(true, MEM_BASE_REG, 0, 0);
    a.movz(true, MEM_LEN_REG, 0, 0);
    if let Some((min_pages, declared_max)) = module.memory {
        let lbl_have_lim = a.new_label();
        let lbl_mem_done = a.new_label();
        let ps0 = module.memory_page_size_log2;
        let default_lim = if ps0 == 0 {
            if module.memory64 {
                min_pages.max(256u64 << 30)
            } else {
                u32::MAX as u64
            }
        } else if module.memory64 {
            min_pages.max(1 << 22) // 256 GiB virtual cap (MAP_NORESERVE; 0 physical RAM until touched)
        } else {
            65_536
        };
        emit_load_off(
            &mut a,
            Ty::I64,
            Some(Reg::X19),
            None,
            CTX_REG,
            OFF_EXEC_MEM_LIMIT,
            SGP3,
        );
        a.cbnz(true, Reg::X19, lbl_have_lim);
        a.mov_imm64(Reg::X19, default_lim);
        a.bind(lbl_have_lim);
        a.mov_imm64(Reg::X4, min_pages);
        a.cmp_r(true, Reg::X4, Reg::X19);
        a.b_cond(Cond::Hi, fail_alloc);
        let hard_cap = if ps0 == 0 {
            if module.memory64 {
                1u64 << 44
            } else {
                u32::MAX as u64
            }
        } else if module.memory64 {
            1u64 << 28
        } else {
            65_536
        };
        a.mov_imm64(Reg::X20, declared_max.min(hard_cap));
        a.cmp_r(true, Reg::X19, Reg::X20);
        a.csel(true, Reg::X20, Reg::X19, Reg::X20, Cond::Lo);
        a.cmp_r(true, Reg::X4, Reg::X20);
        a.b_cond(Cond::Hi, fail_alloc);
        if layout.use_guard_pages {
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X20),
                None,
                CTX_REG,
                OFF_MEM_MAX_PAGES,
                SGP3,
            );
            a.mov_imm64(Reg::X19, A64_GUARD_RESERVE_BYTES);
        } else {
            a.cbz(true, Reg::X20, lbl_mem_done);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X20),
                None,
                CTX_REG,
                OFF_MEM_MAX_PAGES,
                SGP3,
            );
            if ps0 != 0 {
                a.lsl_imm(true, Reg::X19, Reg::X20, ps0);
            } else {
                a.mov_imm64(Reg::X4, 65_535);
                a.mov_imm64(Reg::X5, !65_535u64);
                a.add_r(true, Reg::X19, Reg::X20, Reg::X4);
                a.and_r(true, Reg::X19, Reg::X19, Reg::X5);
            }
        }
        a.movz(true, Reg::X0, 0, 0);
        a.mov_r(true, Reg::X1, Reg::X19);
        a.movz(true, Reg::X2, 0, 0);
        a.mov_imm32(Reg::X3, 0x4022);
        a.mov_imm64(Reg::X4, u64::MAX);
        a.movz(true, Reg::X5, 0, 0);
        emit_syscall(&mut a, SYS_MMAP);
        a.mov_imm64(Reg::X4, (-4095i64) as u64);
        a.cmp_r(true, Reg::X0, Reg::X4);
        a.b_cond(Cond::Hs, fail_alloc);
        a.mov_r(true, MEM_BASE_REG, Reg::X0);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(MEM_BASE_REG),
            None,
            CTX_REG,
            OFF_MEM_BASE,
            SGP3,
        );
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X19),
            None,
            CTX_REG,
            OFF_MEM_RESERVE_BYTES,
            SGP3,
        );
        if min_pages > 0 && min_pages <= hard_cap {
            let init_guest = min_pages << ps0;
            let init_commit = (init_guest + 65_535) & !65_535;
            a.mov_imm64(MEM_LEN_REG, init_guest);
            a.mov_r(true, Reg::X0, MEM_BASE_REG);
            a.mov_imm64(Reg::X1, init_commit);
            a.mov_imm32(Reg::X2, 3);
            emit_syscall(&mut a, SYS_MPROTECT);
            a.mov_imm64(Reg::X4, (-4095i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X4);
            a.b_cond(Cond::Hs, fail_alloc);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(MEM_LEN_REG),
                None,
                CTX_REG,
                OFF_MEM_LEN,
                SGP3,
            );
        }
        a.bind(lbl_mem_done);
    }

    // Reserve & commit additional linear memories `1..N` (`multi-memory`).
    for (mi, em) in module.extra_memories.iter().enumerate() {
        let desc_off = layout.extra_mem_offs[mi];
        let eps = em.page_size_log2;
        let hard_cap = if eps == 0 {
            if em.memory64 {
                1u64 << 44
            } else {
                u32::MAX as u64
            }
        } else if em.memory64 {
            1u64 << 28
        } else {
            65_536
        };
        if em.min_pages > hard_cap {
            a.b(fail_alloc);
            continue;
        }
        let default_cap = if eps == 0 {
            if em.memory64 {
                em.min_pages.max(8u64 << 30).min(hard_cap)
            } else {
                u32::MAX as u64
            }
        } else if em.memory64 {
            em.min_pages.max(131_072).min(hard_cap)
        } else {
            65_536
        };
        let eff_max = em.max_pages.min(default_cap);
        if eff_max == 0 {
            continue;
        }
        a.mov_imm64(Reg::X4, eff_max);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X4),
            None,
            CTX_REG,
            desc_off + 16,
            SGP3,
        );
        let reserve_bytes = ((eff_max << eps) + 65_535) & !65_535;
        a.mov_imm64(Reg::X1, reserve_bytes);
        a.mov_r(true, Reg::X19, Reg::X1);
        a.movz(true, Reg::X0, 0, 0);
        a.movz(true, Reg::X2, 0, 0);
        a.mov_imm32(Reg::X3, 0x4022);
        a.mov_imm64(Reg::X4, u64::MAX);
        a.movz(true, Reg::X5, 0, 0);
        emit_syscall(&mut a, SYS_MMAP);
        a.mov_imm64(Reg::X4, (-4095i64) as u64);
        a.cmp_r(true, Reg::X0, Reg::X4);
        a.b_cond(Cond::Hs, fail_alloc);
        a.mov_r(true, Reg::X20, Reg::X0);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X20),
            None,
            CTX_REG,
            desc_off,
            SGP3,
        );
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X19),
            None,
            CTX_REG,
            desc_off + 24,
            SGP3,
        );
        if em.min_pages > 0 {
            let init_len = em.min_pages << eps;
            let init_commit = (init_len + 65_535) & !65_535;
            a.mov_r(true, Reg::X0, Reg::X20);
            a.mov_imm64(Reg::X1, init_commit);
            a.mov_imm32(Reg::X2, 3);
            emit_syscall(&mut a, SYS_MPROTECT);
            a.mov_imm64(Reg::X4, (-4095i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X4);
            a.b_cond(Cond::Hs, fail_alloc);
            a.mov_imm64(Reg::X4, init_len);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                desc_off + 8,
                SGP3,
            );
        }
    }

    // Exception arena slab (demand-paged RW, EH modules only).
    if let Some(exn_off) = layout.exn_state_off {
        a.movz(true, Reg::X0, 0, 0);
        a.mov_imm64(Reg::X1, EXN_SLAB_BYTES as u64);
        a.mov_imm32(Reg::X2, 3);
        a.mov_imm32(Reg::X3, 0x22);
        a.mov_imm64(Reg::X4, u64::MAX);
        a.movz(true, Reg::X5, 0, 0);
        emit_syscall(&mut a, SYS_MMAP);
        a.mov_imm64(Reg::X4, (-4095i64) as u64);
        a.cmp_r(true, Reg::X0, Reg::X4);
        a.b_cond(Cond::Hs, fail_alloc);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X0),
            None,
            CTX_REG,
            exn_off + 8,
            SGP3,
        );
        a.mov_imm64(Reg::X4, 16);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X4),
            None,
            CTX_REG,
            exn_off + 16,
            SGP3,
        );
        a.mov_imm64(Reg::X4, EXN_SLAB_BYTES as u64);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X4),
            None,
            CTX_REG,
            exn_off + 24,
            SGP3,
        );
    }

    // Dynamic tables (demand-paged RW mmap, allocated ONLY when `dyn_tables` non-empty).
    for &(desc_off, min_len, max_len) in layout.dyn_tables.values() {
        let reserve_bytes = if max_len > 0 {
            ((u64::from(max_len) * 8) + 4095) & !4095
        } else {
            0
        };
        if reserve_bytes > 0 {
            a.movz(true, Reg::X0, 0, 0);
            a.mov_imm64(Reg::X1, reserve_bytes);
            a.mov_imm32(Reg::X2, 3);
            a.mov_imm32(Reg::X3, 0x22);
            a.mov_imm64(Reg::X4, u64::MAX);
            a.movz(true, Reg::X5, 0, 0);
            emit_syscall(&mut a, SYS_MMAP);
            a.mov_imm64(Reg::X4, (-4095i64) as u64);
            a.cmp_r(true, Reg::X0, Reg::X4);
            a.b_cond(Cond::Hs, fail_alloc);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X0),
                None,
                CTX_REG,
                desc_off,
                SGP3,
            );
            a.mov_imm32(Reg::X4, min_len);
            emit_store_off(
                &mut a,
                Ty::I32,
                Some(Reg::X4),
                None,
                CTX_REG,
                desc_off + 8,
                SGP3,
            );
            a.mov_imm32(Reg::X4, max_len);
            emit_store_off(
                &mut a,
                Ty::I32,
                Some(Reg::X4),
                None,
                CTX_REG,
                desc_off + 12,
                SGP3,
            );
            a.mov_imm64(Reg::X4, reserve_bytes);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X4),
                None,
                CTX_REG,
                desc_off + 16,
                SGP3,
            );
        }
    }

    // Native PGO counter buffer (`--pgo-gen` only).
    if let Some(ref pgo) = layout.pgo_gen {
        a.movz(true, Reg::X0, 0, 0);
        a.mov_imm64(Reg::X1, pgo.alloc_bytes as u64);
        a.mov_imm32(Reg::X2, 3);
        a.mov_imm32(Reg::X3, 0x22);
        a.mov_imm64(Reg::X4, u64::MAX);
        a.movz(true, Reg::X5, 0, 0);
        emit_syscall(&mut a, SYS_MMAP);
        a.mov_imm64(Reg::X4, (-4095i64) as u64);
        a.cmp_r(true, Reg::X0, Reg::X4);
        a.b_cond(Cond::Hs, fail_alloc);
        emit_store_off(
            &mut a,
            Ty::I64,
            Some(Reg::X0),
            None,
            CTX_REG,
            pgo.ctx_ptr_off,
            SGP3,
        );
        a.mov_imm64(Reg::X4, crate::pgo::WTPGO1_MAGIC_U64);
        a.str_uimm(true, Reg::X4, Reg::X0, 0);
        a.mov_imm32(Reg::X4, pgo.n_defs);
        a.str_uimm(false, Reg::X4, Reg::X0, 8);
        a.mov_imm32(Reg::X4, pgo.n_ci_sites);
        a.str_uimm(false, Reg::X4, Reg::X0, 12);
        a.mov_imm64(Reg::X4, pgo.module_hash_lo);
        a.str_uimm(true, Reg::X4, Reg::X0, 16);
        a.str_uimm(true, Reg::XZR, Reg::X0, 24);
    }

    // Install SIGSEGV guard-page handler (standalone memory32 ONLY!).
    let lbl_sig_handler = a.new_label();
    if layout.use_guard_pages {
        // struct kernel_sigaction at [SP + 0..32]:
        //   +0: sa_handler, +8: sa_flags (SA_SIGINFO=4), +16: sa_restorer (0), +24: sa_mask (0)
        a.adr(Reg::X4, lbl_sig_handler);
        a.str_uimm(true, Reg::X4, Reg::SP, 0);
        a.mov_imm64(Reg::X4, SA_SIGINFO);
        a.str_uimm(true, Reg::X4, Reg::SP, 8);
        a.str_uimm(true, Reg::XZR, Reg::SP, 16);
        a.str_uimm(true, Reg::XZR, Reg::SP, 24);
        a.mov_imm32(Reg::X0, SIGSEGV);
        a.mov_r(true, Reg::X1, Reg::SP);
        a.movz(true, Reg::X2, 0, 0);
        a.mov_imm32(Reg::X3, 8); // sizeof(kernel_sigset_t)
        emit_syscall(&mut a, SYS_RT_SIGACTION);
        a.mov_imm64(Reg::X4, (-4095i64) as u64);
        a.cmp_r(true, Reg::X0, Reg::X4);
        a.b_cond(Cond::Hs, fail_alloc);
    }

    // Run HELPER_INITIALIZE and optional standalone `_start` / `main`.
    a.bl_reloc(A64RelocTarget::Helper(HELPER_INITIALIZE));
    a.cbnz(false, SGP1, after_start);
    if let Some((entry_f, returns_i32)) = module.standalone_start {
        a.bl_reloc(A64RelocTarget::Func(entry_f));
        if returns_i32 {
            let skip_ret = a.new_label();
            a.cbnz(false, SGP1, skip_ret);
            a.sxtw(Reg::X0, Reg::X0);
            emit_store_off(
                &mut a,
                Ty::I64,
                Some(Reg::X0),
                None,
                CTX_REG,
                OFF_EXEC_EXIT_CODE,
                SGP3,
            );
            a.bind(skip_ret);
        }
    }

    a.bind(after_start);
    let normal_exit = a.new_label();
    a.cbz(false, SGP1, normal_exit);
    a.cmp_imm(false, SGP1, u16::from(TRAP_EXIT));
    a.b_cond(Cond::Ne, trap_exit);

    a.bind(normal_exit);
    if let Some(ref pgo) = layout.pgo_gen {
        super::super::runtime::emit_a64_flush_pgo_profile(&mut a, CTX_REG, pgo);
    }
    emit_load_off(
        &mut a,
        Ty::I64,
        Some(Reg::X0),
        None,
        CTX_REG,
        OFF_EXEC_EXIT_CODE,
        SGP3,
    );
    emit_syscall(&mut a, SYS_EXIT_GROUP);

    // Trap exit: print canonical TRAP_MESSAGES[W16 - 1] + "\n" to stderr (fd=2), exit(1).
    a.bind(trap_exit);
    let exit_one = a.new_label();
    a.uxtb(Reg::X9, SGP1);
    if layout.exn_state_off.is_some() {
        let not_exn = a.new_label();
        a.cmp_imm(false, Reg::X9, u16::from(INTERNAL_EXN_SIGNAL));
        a.b_cond(Cond::Ne, not_exn);
        let exn_msg = b"Exception: uncaught wasm exception\n";
        let exn_off = a.add_local_rodata(1, exn_msg);
        a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(exn_off));
        a.mov_imm32(Reg::X13, exn_msg.len() as u32);
        a.mov_imm32(Reg::X14, 2);
        emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
        a.b(exit_one);
        a.bind(not_exn);
    }
    a.sub_imm(false, Reg::X9, Reg::X9, 1);
    a.cmp_imm(
        false,
        Reg::X9,
        crate::x64::runtime::TRAP_MESSAGES.len() as u16,
    );
    a.b_cond(Cond::Hs, exit_one);
    a.adr_reloc(Reg::X10, A64RelocTarget::Rodata(tables.trap_table_off));
    a.lsl_imm(true, Reg::X9, Reg::X9, 3);
    a.add_r(true, Reg::X9, Reg::X10, Reg::X9);
    a.ldrsw_uimm(Reg::X12, Reg::X9, 0);
    a.add_r(true, Reg::X12, Reg::X10, Reg::X12); // msg ptr
    a.ldr_uimm(false, Reg::X13, Reg::X9, 4); // msg len
    a.mov_imm32(Reg::X14, 2); // stderr
    emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
    let nl_off = a.add_local_rodata(1, b"\n");
    a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(nl_off));
    a.mov_imm32(Reg::X13, 1);
    a.mov_imm32(Reg::X14, 2);
    emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
    a.bind(exit_one);
    a.mov_imm32(Reg::X0, 1);
    emit_syscall(&mut a, SYS_EXIT_GROUP);

    a.bind(fail_usage);
    let umsg = b"invalid standalone runner option or --allow-files directory\n";
    let uoff = a.add_local_rodata(1, umsg);
    a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(uoff));
    a.mov_imm32(Reg::X13, umsg.len() as u32);
    a.mov_imm32(Reg::X14, 2);
    emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
    a.mov_imm32(Reg::X0, 2);
    emit_syscall(&mut a, SYS_EXIT_GROUP);

    a.bind(fail_alloc);
    let oom_off = a.add_local_rodata(1, b"allocation failed\n");
    a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(oom_off));
    a.mov_imm32(Reg::X13, 18);
    a.mov_imm32(Reg::X14, 2);
    emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
    a.mov_imm32(Reg::X0, 1);
    emit_syscall(&mut a, SYS_EXIT_GROUP);

    if layout.use_guard_pages {
        // Linux AArch64 SA_SIGINFO handler: (X0=sig, X1=siginfo_t*, X2=ucontext_t*)
        // Exact Linux arm64 ABI offsets:
        //   siginfo_t.si_addr = +16
        //   ucontext_t.uc_mcontext.regs[27] (MEM_BASE_REG) = 184 + 27*8 = 400
        //   ucontext_t.uc_mcontext.regs[28] (CTX_REG)      = 184 + 28*8 = 408
        let not_ours = a.new_label();
        a.bind(lbl_sig_handler);
        a.ldr_uimm(true, Reg::X9, Reg::X1, 16); // si_addr
        a.ldr_uimm(true, Reg::X10, Reg::X2, 408); // ucontext X28 (Ctx*)
        a.cbz(true, Reg::X10, not_ours);
        a.ldr_uimm(true, Reg::X11, Reg::X2, 400); // ucontext X27 (mem_base)
        a.cbz(true, Reg::X11, not_ours);
        a.ldr_uimm(true, Reg::X12, Reg::X10, OFF_MEM_BASE as u32);
        a.cmp_r(true, Reg::X11, Reg::X12);
        a.b_cond(Cond::Ne, not_ours);
        a.sub_r(true, Reg::X9, Reg::X9, Reg::X11); // fault_off = si_addr - mem_base
        a.mov_imm64(Reg::X12, A64_GUARD_RESERVE_BYTES);
        a.cmp_r(true, Reg::X9, Reg::X12);
        a.b_cond(Cond::Hs, not_ours);
        // Confirmed linear-memory guard-page OOB: async-signal-safe write + exit_group(1).
        let oob_msg = b"out of bounds memory access\n";
        let oob_off = a.add_local_rodata(1, oob_msg);
        a.adr_reloc(Reg::X12, A64RelocTarget::LocalRodata(oob_off));
        a.mov_imm32(Reg::X13, oob_msg.len() as u32);
        a.mov_imm32(Reg::X14, 2);
        emit_write_all(&mut a, Reg::X14, Reg::X12, Reg::X13);
        a.mov_imm32(Reg::X0, 1);
        emit_syscall(&mut a, SYS_EXIT_GROUP);

        // Not our linear-memory guard fault: restore SIG_DFL and return to re-fault authentically.
        a.bind(not_ours);
        a.sub_imm(true, Reg::SP, Reg::SP, 32);
        a.str_uimm(true, Reg::XZR, Reg::SP, 0);
        a.str_uimm(true, Reg::XZR, Reg::SP, 8);
        a.str_uimm(true, Reg::XZR, Reg::SP, 16);
        a.str_uimm(true, Reg::XZR, Reg::SP, 24);
        a.mov_imm32(Reg::X0, SIGSEGV);
        a.mov_r(true, Reg::X1, Reg::SP);
        a.movz(true, Reg::X2, 0, 0);
        a.mov_imm32(Reg::X3, 8);
        emit_syscall(&mut a, SYS_RT_SIGACTION);
        a.add_imm(true, Reg::SP, Reg::SP, 32);
        a.ret();
    }

    a.finish()?;
    Ok(a)
}
