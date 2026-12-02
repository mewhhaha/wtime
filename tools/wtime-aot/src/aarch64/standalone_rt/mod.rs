//! Standalone Linux AArch64 (`ET_EXEC`) runtime:
//! - Guard-page `8 GiB + 64 KiB` `PROT_NONE` reservation + `rt_sigaction(SIGSEGV)` handler
//!   (`X64Target::StandaloneExec`, `memory32` ONLY — zero signal handlers in `--cdylib` `.so`!)
//! - Full WASI / Goose / `env` standalone direct-syscall import trampolines matching `x64/standalone_rt.rs`
//! - Pure-AArch64 Ryū 128-bit shortest round-trip `f64`/`f32` formatter (`HELPER_GOOSE_FMT_FLOAT`).

mod env_imports;
mod float_fmt;
mod fs;
mod start;
mod wasi_goose;

pub use float_fmt::emit_a64_helper_goose_fmt_float;
pub use fs::{emit_a64_helper_standalone_fs, emit_a64_helper_standalone_reserve_copy};
pub use start::emit_a64_standalone_start;

use crate::x64::ir::Ty;
use crate::x64::module::X64Module;
use crate::x64::{OFF_EXEC_CLOCK_QUANTUM, OFF_MEM_LEN};

use super::asm::{A64Asm, A64RelocTarget, Cond, Label, Reg};
use super::lower::{CTX_REG, SGP3, emit_load_off};

pub(super) const SYS_GETCWD: u64 = 17;
pub(super) const SYS_MKDIRAT: u64 = 34;
pub(super) const SYS_UNLINKAT: u64 = 35;
pub(super) const SYS_RENAMEAT: u64 = 38;
pub(super) const SYS_OPENAT: u64 = 56;
pub(super) const SYS_CLOSE: u64 = 57;
pub(super) const SYS_READ: u64 = 63;
pub(super) const SYS_WRITE: u64 = 64;
pub(super) const SYS_READLINKAT: u64 = 78;
pub(super) const SYS_FSTAT: u64 = 80;
pub(super) const SYS_EXIT_GROUP: u64 = 94;
pub(super) const SYS_NANOSLEEP: u64 = 101;
pub(super) const SYS_CLOCK_GETTIME: u64 = 113;
pub(super) const SYS_RT_SIGACTION: u64 = 134;
pub(super) const SYS_MUNMAP: u64 = 215;
pub(super) const SYS_MMAP: u64 = 222;
pub(super) const SYS_MPROTECT: u64 = 226;
pub(super) const SYS_GETRANDOM: u64 = 278;
pub(super) const SYS_OPENAT2: u64 = 437;

pub(super) const AT_REMOVEDIR: u32 = 0x200;
pub(super) const FS_OPEN_FILE_PARENT: u32 = 6;
pub(super) const FS_OPEN_DIR_PARENT: u32 = 7;
pub(super) const FS_OPEN_PATH: u32 = 8;

pub(super) const AT_FDCWD: u64 = (-100i64) as u64;
pub(super) const O_RDONLY: u32 = 0;
pub(super) const O_WRONLY: u32 = 1;
pub(super) const O_CREAT: u32 = 0x40;
pub(super) const O_TRUNC: u32 = 0x200;
pub(super) const O_APPEND: u32 = 0x400;
pub(super) const O_DIRECTORY_A64: u32 = 0x4000;
pub(super) const O_NOFOLLOW_A64: u32 = 0x8000;
pub(super) const O_CLOEXEC: u32 = 0x80000;
pub(super) const O_PATH: u32 = 0x200000;
pub(super) const RESOLVE_BENEATH: u64 = 0x08;
pub(super) const A64_STAT_OFF_MODE: i32 = 16;
pub(super) const A64_STAT_OFF_SIZE: i32 = 48;

pub(super) const CLOCK_REALTIME: u32 = 0;
pub(super) const CLOCK_MONOTONIC: u32 = 1;
pub(super) const SIGSEGV: u32 = 11;
pub(super) const SA_SIGINFO: u64 = 4;

/// 8 GiB + 64 KiB guard-page reservation covering every possible `u32(addr) + u32(offset)` access.
pub const A64_GUARD_RESERVE_BYTES: u64 = (1u64 << 33) + 65_536;

pub(super) fn emit_syscall(asm: &mut A64Asm, num: u64) {
    asm.mov_imm64(Reg::X8, num);
    asm.svc(0);
}

/// Emits `clock_gettime(clk_id, [SP + ts_off])` and returns nanoseconds (`sec * 1e9 + nsec`) in `X0`.
pub(super) fn emit_clock_ns(a: &mut A64Asm, clk_id: u32, ts_off: u16) {
    a.mov_imm32(Reg::X0, clk_id);
    if ts_off == 0 {
        a.mov_r(true, Reg::X1, Reg::SP);
    } else {
        a.add_imm(true, Reg::X1, Reg::SP, ts_off);
    }
    emit_syscall(a, SYS_CLOCK_GETTIME);
    a.ldr_uimm(true, Reg::X0, Reg::SP, u32::from(ts_off));
    a.ldr_uimm(true, Reg::X1, Reg::SP, u32::from(ts_off) + 8);
    a.mov_imm64(Reg::X2, 1_000_000_000);
    a.mul(true, Reg::X0, Reg::X0, Reg::X2);
    a.add_r(true, Reg::X0, Reg::X0, Reg::X1);
}

/// Loads the clock quantum into `X9` and sets Z if clocks are denied.
pub(super) fn emit_check_clock_policy(a: &mut A64Asm) {
    a.ldr_uimm(true, Reg::X9, CTX_REG, OFF_EXEC_CLOCK_QUANTUM as u32);
    a.mov_imm64(Reg::X10, u64::MAX);
    a.cmp_r(true, Reg::X9, Reg::X10);
}

/// Rounds the timestamp in `X0` down to a multiple of the quantum in `X9`.
pub(super) fn emit_coarsen_clock_ns(a: &mut A64Asm) {
    let lbl_done = a.new_label();
    a.cbz(true, Reg::X9, lbl_done);
    a.udiv(true, Reg::X10, Reg::X0, Reg::X9);
    a.mul(true, Reg::X0, Reg::X10, Reg::X9);
    a.bind(lbl_done);
}

/// Loops `SYS_WRITE` on partial writes and `-EINTR` (`-4`).
/// Inputs: `fd_reg`, `ptr_reg` (advanced), `len_reg` (decremented). Clobbers `X0, X1, X2, X8, X11`.
pub(super) fn emit_write_all(a: &mut A64Asm, fd_reg: Reg, ptr_reg: Reg, len_reg: Reg) {
    let lp = a.new_label();
    let done = a.new_label();
    a.bind(lp);
    a.cbz(true, len_reg, done);
    a.mov_r(true, Reg::X0, fd_reg);
    a.mov_r(true, Reg::X1, ptr_reg);
    a.mov_r(true, Reg::X2, len_reg);
    emit_syscall(a, SYS_WRITE);
    a.mov_imm64(Reg::X11, (-4i64) as u64);
    a.cmp_r(true, Reg::X0, Reg::X11);
    a.b_cond(Cond::Eq, lp);
    a.cmp_imm(true, Reg::X0, 0);
    a.b_cond(Cond::Le, done);
    a.add_r(true, ptr_reg, ptr_reg, Reg::X0);
    a.sub_r(true, len_reg, len_reg, Reg::X0);
    a.b(lp);
    a.bind(done);
}

/// Checks `ptr + len <= [CTX_REG + OFF_MEM_LEN]` without unsigned wrap; jumps to `oob` on failure.
/// Clobbers `X11` and `SGP3 (X24)`.
pub(super) fn emit_check_range(a: &mut A64Asm, ptr_reg: Reg, len_reg: Reg, oob: Label) {
    a.adds_r(true, Reg::X11, ptr_reg, len_reg);
    a.b_cond(Cond::Hs, oob);
    emit_load_off(a, Ty::I64, Some(SGP3), None, CTX_REG, OFF_MEM_LEN, SGP3);
    a.cmp_r(true, Reg::X11, SGP3);
    a.b_cond(Cond::Hi, oob);
}

/// Formats unsigned 64-bit `val_reg` in decimal right-to-left ending at `[SP + buf_end_off]`.
/// Returns `X4 = start_ptr`, `X5 = len`. Clobbers `val_reg, X4, X5, X6, X7, X9, X10`.
pub(super) fn emit_fmt_u64_to_buf(a: &mut A64Asm, val_reg: Reg, buf_end_off: u16) {
    a.add_imm(true, Reg::X7, Reg::SP, buf_end_off);
    a.mov_r(true, Reg::X4, Reg::X7);
    a.mov_imm32(Reg::X6, 10);
    let lp = a.new_label();
    a.bind(lp);
    a.udiv(true, Reg::X9, val_reg, Reg::X6);
    a.msub(true, Reg::X10, Reg::X9, Reg::X6, val_reg);
    a.add_imm(false, Reg::X10, Reg::X10, u16::from(b'0'));
    a.sub_imm(true, Reg::X7, Reg::X7, 1);
    a.strb_uimm(Reg::X10, Reg::X7, 0);
    a.mov_r(true, val_reg, Reg::X9);
    a.cbnz(true, val_reg, lp);
    a.sub_r(true, Reg::X5, Reg::X4, Reg::X7);
    a.mov_r(true, Reg::X4, Reg::X7);
}

pub(super) fn emit_proc_fd_path(a: &mut A64Asm, path: u16, digits_end: u16) {
    let pfd_pref = a.add_local_rodata(1, b"/proc/self/fd/");
    a.adr_reloc(Reg::X1, A64RelocTarget::LocalRodata(pfd_pref));
    for i in 0..14u32 {
        a.ldrb_uimm(Reg::X2, Reg::X1, i);
        a.strb_uimm(Reg::X2, Reg::SP, u32::from(path) + i);
    }
    emit_fmt_u64_to_buf(a, Reg::X0, digits_end); // X4 = digits, X5 = len
    a.add_imm(true, Reg::X1, Reg::SP, path + 14);
    a.movz(true, Reg::X2, 0, 0);
    let lbl_cp_fd = a.new_label();
    a.bind(lbl_cp_fd);
    a.ldrb_reg(Reg::X3, Reg::X4, Reg::X2, false);
    a.strb_reg(Reg::X3, Reg::X1, Reg::X2, false);
    a.add_imm(true, Reg::X2, Reg::X2, 1);
    a.cmp_r(true, Reg::X2, Reg::X5);
    a.b_cond(Cond::Lo, lbl_cp_fd);
    a.strb_reg(Reg::XZR, Reg::X1, Reg::X2, false);
}

/// Emits a direct-syscall AArch64 import trampoline for `Target::StandaloneExec`, matching
/// `x64::standalone_rt::emit_standalone_import_trampoline` across WASI, Goose, and `env` imports.
pub fn emit_a64_standalone_import_trampoline(
    module: &X64Module,
    k: usize,
) -> Result<A64Asm, String> {
    let (ref mname, ref fname) = module.imports[k];
    let ty = module
        .func_type(k)
        .ok_or_else(|| format!("aarch64: missing import type {k}"))?;
    let is_mem64 = module.memory64;
    let mut a = wasi_goose::try_emit_import(mname, fname, ty, is_mem64)
        .or_else(|| fs::try_emit_import(mname, fname, ty))
        .or_else(|| env_imports::try_emit_import(mname, fname, ty))
        .ok_or_else(|| format!("aarch64: unsupported standalone import `{mname}::{fname}`"))?;
    a.finish()?;
    Ok(a)
}
