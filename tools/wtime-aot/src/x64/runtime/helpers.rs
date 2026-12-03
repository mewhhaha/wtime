//! Core x86-64 runtime helpers: float-to-int truncation, host callbacks,
//! import trampolines, module initialization, global lookup, and atomics.

use wtime_types::ValType;

use super::super::asm::{Asm, Cond, Gp, Mem, RelocTarget, Xmm};
use super::super::ir::TruncOp;
use super::super::module::{X64ConstVal, X64Module};
use super::super::{
    CtxLayout, HELPER_HOST_CALL, OFF_ACTIVE_GUEST_RSP, OFF_GUARD_RESUME_PC, OFF_GUARD_RESUME_SP,
    OFF_HOST_FN, OFF_HOST_RSP, OFF_HOST_USER_CTX, OFF_MEM_LEN, RodataConsts, TRAP_ALLOC_FAILED,
    TRAP_HOST, TRAP_INT_OVERFLOW, TRAP_INVALID_CONV, TRAP_OOB, TRAP_TABLE_OOB, gc_rt,
};
use super::bindings::branch_if_rw_bound;
use super::{RuntimeTables, emit_pinned_load, emit_pinned_store};

/// Emits all 16 float-to-integer truncation helpers (`HELPER_TRUNC_BASE + 0..=15`).
///
/// ABI:
/// - Input: `Xmm15`
/// - Output: `Rax` (32-bit zero-extended for `I32*`, 64-bit for `I64*`), `R11d = 0 | 6 | 7`
/// - Clobbers ONLY `Rax, R10, R11, Xmm14, Xmm15` (preserves all other GP & `Xmm0..Xmm13`).
pub fn emit_trunc_helper(top: TruncOp, ro: &RodataConsts) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(128);
    let is_sat = !top.can_trap();
    let is_f64 = matches!(
        top,
        TruncOp::I32F64S
            | TruncOp::I32F64U
            | TruncOp::I64F64S
            | TruncOp::I64F64U
            | TruncOp::I32F64SatS
            | TruncOp::I32F64SatU
            | TruncOp::I64F64SatS
            | TruncOp::I64F64SatU
    );
    let is_i64 = matches!(
        top,
        TruncOp::I64F32S
            | TruncOp::I64F32U
            | TruncOp::I64F64S
            | TruncOp::I64F64U
            | TruncOp::I64F32SatS
            | TruncOp::I64F32SatU
            | TruncOp::I64F64SatS
            | TruncOp::I64F64SatU
    );
    let is_unsigned = matches!(
        top,
        TruncOp::I32F32U
            | TruncOp::I32F64U
            | TruncOp::I64F32U
            | TruncOp::I64F64U
            | TruncOp::I32F32SatU
            | TruncOp::I32F64SatU
            | TruncOp::I64F32SatU
            | TruncOp::I64F64SatU
    );

    let lbl_nan = a.new_label();
    let lbl_under = a.new_label();
    let lbl_over = a.new_label();

    let load_const = |a: &mut Asm, dst: Xmm, off: u32| {
        if is_f64 {
            a.movsd_rip(dst, RelocTarget::Rodata(off));
        } else {
            a.movss_rip(dst, RelocTarget::Rodata(off));
        }
    };
    let ucomi = |a: &mut Asm, x: Xmm, y: Xmm| {
        if is_f64 {
            a.ucomisd(x, y);
        } else {
            a.ucomiss(x, y);
        }
    };

    // 1. Check NaN first so all subsequent `ucomis*` comparisons are strictly ordered.
    ucomi(&mut a, Xmm::Xmm15, Xmm::Xmm15);
    a.jcc(Cond::P, lbl_nan);

    // 2. Check lower & upper bounds.
    // - Signed I32 from F32: valid iff x >= -2^31 && x < +2^31
    // - Signed I32 from F64: valid iff x > -2^31 - 1 (-2147483649.0) && x < +2^31
    // - Unsigned I32 from F32/F64: valid iff x > -1.0 && x < +2^32
    // - Signed I64 from F32/F64: valid iff x >= -2^63 && x < +2^63
    // - Unsigned I64 from F32/F64: valid iff x > -1.0 && x < +2^64
    let (lo_off, lo_cond, hi_off) = match (is_i64, is_unsigned, is_f64) {
        (false, false, false) => (ro.f32_neg_2p31, Cond::B, ro.f32_2p31),
        (false, false, true) => (ro.f64_neg_2p31_m1, Cond::Be, ro.f64_2p31),
        (false, true, false) => (ro.f32_neg_one, Cond::Be, ro.f32_2p32),
        (false, true, true) => (ro.f64_neg_one, Cond::Be, ro.f64_2p32),
        (true, false, false) => (ro.f32_neg_2p63, Cond::B, ro.f32_2p63),
        (true, false, true) => (ro.f64_neg_2p63, Cond::B, ro.f64_2p63),
        (true, true, false) => (ro.f32_neg_one, Cond::Be, ro.f32_2p64),
        (true, true, true) => (ro.f64_neg_one, Cond::Be, ro.f64_2p64),
    };

    load_const(&mut a, Xmm::Xmm14, lo_off);
    ucomi(&mut a, Xmm::Xmm15, Xmm::Xmm14);
    a.jcc(lo_cond, lbl_under);

    load_const(&mut a, Xmm::Xmm14, hi_off);
    ucomi(&mut a, Xmm::Xmm15, Xmm::Xmm14);
    a.jcc(Cond::Ae, lbl_over);

    // 3. In-range conversion.
    match (is_i64, is_unsigned) {
        (false, false) => {
            if is_f64 {
                a.cvttsd2si(false, Gp::Rax, Xmm::Xmm15);
            } else {
                a.cvttss2si(false, Gp::Rax, Xmm::Xmm15);
            }
            a.xor_rr(false, Gp::R11, Gp::R11);
            a.ret();
        }
        (false, true) => {
            // Range (-1, 2^32) fits cleanly in signed 64-bit integer; then zero-extend to 32-bit.
            if is_f64 {
                a.cvttsd2si(true, Gp::Rax, Xmm::Xmm15);
            } else {
                a.cvttss2si(true, Gp::Rax, Xmm::Xmm15);
            }
            a.mov_rr(false, Gp::Rax, Gp::Rax);
            a.xor_rr(false, Gp::R11, Gp::R11);
            a.ret();
        }
        (true, false) => {
            if is_f64 {
                a.cvttsd2si(true, Gp::Rax, Xmm::Xmm15);
            } else {
                a.cvttss2si(true, Gp::Rax, Xmm::Xmm15);
            }
            a.xor_rr(false, Gp::R11, Gp::R11);
            a.ret();
        }
        (true, true) => {
            let lbl_hi = a.new_label();
            let p63 = if is_f64 { ro.f64_2p63 } else { ro.f32_2p63 };
            load_const(&mut a, Xmm::Xmm14, p63);
            ucomi(&mut a, Xmm::Xmm15, Xmm::Xmm14);
            a.jcc(Cond::Ae, lbl_hi);
            if is_f64 {
                a.cvttsd2si(true, Gp::Rax, Xmm::Xmm15);
            } else {
                a.cvttss2si(true, Gp::Rax, Xmm::Xmm15);
            }
            a.xor_rr(false, Gp::R11, Gp::R11);
            a.ret();
            a.bind(lbl_hi);
            if is_f64 {
                a.subsd(Xmm::Xmm15, Xmm::Xmm14);
                a.cvttsd2si(true, Gp::Rax, Xmm::Xmm15);
            } else {
                a.subss(Xmm::Xmm15, Xmm::Xmm14);
                a.cvttss2si(true, Gp::Rax, Xmm::Xmm15);
            }
            a.mov_ri64(Gp::R10, 0x8000_0000_0000_0000);
            a.or_rr(true, Gp::Rax, Gp::R10);
            a.xor_rr(false, Gp::R11, Gp::R11);
            a.ret();
        }
    }

    // 4. Out-of-range / NaN paths.
    if is_sat {
        a.bind(lbl_nan);
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_under);
        match (is_i64, is_unsigned) {
            (_, true) => a.xor_rr(false, Gp::Rax, Gp::Rax),
            (false, false) => a.mov_ri32(Gp::Rax, 0x8000_0000), // i32::MIN zero-extended
            (true, false) => a.mov_ri64(Gp::Rax, 0x8000_0000_0000_0000),
        }
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_over);
        match (is_i64, is_unsigned) {
            (false, false) => a.mov_ri32(Gp::Rax, 0x7fff_ffff),
            (false, true) => a.mov_ri32(Gp::Rax, 0xffff_ffff),
            (true, false) => a.mov_ri64(Gp::Rax, 0x7fff_ffff_ffff_ffff),
            (true, true) => a.mov_ri64(Gp::Rax, 0xffff_ffff_ffff_ffff),
        }
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();
    } else {
        a.bind(lbl_nan);
        a.mov_ri32(Gp::R11, u32::from(TRAP_INVALID_CONV));
        a.ret();

        a.bind(lbl_under);
        a.bind(lbl_over);
        a.mov_ri32(Gp::R11, u32::from(TRAP_INT_OVERFLOW));
        a.ret();
    }

    a.finish_labels()?;
    Ok(a)
}

/// Shared host callback trampoline `HELPER_HOST_CALL(Edi = idx, Rsi = tok, Rdx = arg_bits)`.
/// Runs on guest stack (`rsp % 16 == 8`), switches back to `ctx->host_rsp`, restores host `MXCSR`,
/// invokes `ctx->host_fn(user_ctx, &ac, idx, tok, arg_bits, &res)`, switches back to guest stack,
/// reloads Wasm `MXCSR`, `R13 = mem_len`, and `R12 = g_pinned`, returning `Rax = res` & `R11d = 0 | TRAP_HOST`.
pub fn emit_helper_host_call(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(256);
    let lbl_null_host = a.new_label();
    let lbl_fail_host = a.new_label();

    // Check host_fn != NULL before allocating guest link slots.
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_HOST_FN));
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, lbl_null_host);

    // Guest stack frame: `sub rsp, frame_sz` (`8 + frame_sz % 16 == 0`):
    //   [rsp + 0..96] = saved callee-saved Xmm8..Xmm13 (Stage 2 internal convention)
    //   [rsp + 96]    = prev_active_guest_rsp
    //   [rsp + 104]   = prev_host_rsp
    //   [rsp + 112]   = prev_guard_resume_pc (when `layout.use_guard_pages`) / pad
    //   [rsp + 120]   = prev_guard_resume_sp (when `layout.use_guard_pages`)
    //   [rsp + 128]   = pad (when `layout.use_guard_pages`)
    let link_frame: i32 = if layout.use_guard_pages { 136 } else { 120 };
    a.sub_ri(true, Gp::Rsp, link_frame);
    for (i, xmm) in [
        Xmm::Xmm8,
        Xmm::Xmm9,
        Xmm::Xmm10,
        Xmm::Xmm11,
        Xmm::Xmm12,
        Xmm::Xmm13,
    ]
    .into_iter()
    .enumerate()
    {
        a.movdqu_mx(Mem::base_disp(Gp::Rsp, (i as i32) * 16), xmm);
    }
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R15, OFF_ACTIVE_GUEST_RSP));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 96), Gp::R10);
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R15, OFF_HOST_RSP));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 104), Gp::R10);
    if layout.use_guard_pages {
        a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC));
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 112), Gp::R10);
        a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP));
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 120), Gp::R10);
        a.xor_rr(false, Gp::R10, Gp::R10);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::R10);
    }
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_ACTIVE_GUEST_RSP), Gp::Rsp);

    // Publish pinned global to Ctx before leaving guest.
    emit_pinned_store(&mut a, module, layout);

    // Marshal SysV args 2, 3, 4 BEFORE switching stacks:
    //   Edx = idx (was Edi), Rcx = tok (was Rsi), R8 = arg_bits (was Rdx).
    a.mov_rr(true, Gp::R8, Gp::Rdx);
    a.mov_rr(true, Gp::Rcx, Gp::Rsi);
    a.mov_rr(false, Gp::Rdx, Gp::Rdi);

    // Switch to outer host stack (`rsp % 16 == 0`, `[rsp + 0]` = host MXCSR).
    a.mov_rm(true, Gp::Rsp, Mem::base_disp(Gp::R15, OFF_HOST_RSP));
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));

    // Allocate 32 bytes on host stack (`rsp % 16 == 0`):
    //   [rsp + 0]  = ac.ctx = R15
    //   [rsp + 8]  = ac.mem = R14
    //   [rsp + 16] = u64 res = 0
    a.sub_ri(true, Gp::Rsp, 32);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 0), Gp::R15);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::R14);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::Rax);

    // Finish SysV 6-arg setup: Rdi = user_ctx, Rsi = &ac, R9 = &res.
    a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, OFF_HOST_USER_CTX));
    a.lea(true, Gp::Rsi, Mem::base_disp(Gp::Rsp, 0));
    a.lea(true, Gp::R9, Mem::base_disp(Gp::Rsp, 16));
    a.call_mem(Mem::base_disp(Gp::R15, OFF_HOST_FN));

    // Capture status (`eax`) and `res` (`[rsp + 16]`) before switching back to guest stack.
    a.mov_rr(false, Gp::Rcx, Gp::Rax);
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rsp, 16));

    // Switch back to guest stack and restore guest state.
    // Note: when `module.fixed32.is_some()`, `R13` is a callee-saved GP register preserved by SysV ABI
    // and `mem_len` is immutable, so we must NOT overwrite `R13`!
    a.mov_rm(true, Gp::Rsp, Mem::base_disp(Gp::R15, OFF_ACTIVE_GUEST_RSP));
    a.ldmxcsr_rip(RelocTarget::Rodata(ro.mxcsr_wasm));
    if module.fixed32.is_none() {
        a.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
    }
    emit_pinned_load(&mut a, module, layout);

    // Restore saved callee-saved Xmm8..Xmm13, nesting pointers, and pop 120-byte link frame.
    for (i, xmm) in [
        Xmm::Xmm8,
        Xmm::Xmm9,
        Xmm::Xmm10,
        Xmm::Xmm11,
        Xmm::Xmm12,
        Xmm::Xmm13,
    ]
    .into_iter()
    .enumerate()
    {
        a.movdqu_xm(xmm, Mem::base_disp(Gp::Rsp, (i as i32) * 16));
    }
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::Rsp, 96));
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_ACTIVE_GUEST_RSP), Gp::R10);
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::Rsp, 104));
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_RSP), Gp::R10);
    if layout.use_guard_pages {
        a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::Rsp, 112));
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::R10);
        a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::Rsp, 120));
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP), Gp::R10);
    }
    a.add_ri(true, Gp::Rsp, link_frame);

    a.test_rr(false, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::Ne, lbl_fail_host);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();

    a.bind(lbl_null_host);
    a.bind(lbl_fail_host);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.mov_ri32(Gp::R11, u32::from(TRAP_HOST));
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

/// Emits internal Wasm ABI trampoline `wt_import{k}` for import `k`.
pub fn emit_import_trampoline(
    module: &X64Module,
    layout: &CtxLayout,
    k: usize,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(64);
    let ty = module
        .func_type(k)
        .ok_or("import type index out of range")?;

    if module.imports[k].0 == "squid:par"
        && module.imports[k].1 == "dispatch"
        && module.extra_memories.iter().any(|m| m.host_rw)
    {
        let fail = a.new_label();
        let ok = a.new_label();
        branch_if_rw_bound(&mut a, module, layout, Gp::R15, fail);
        a.jmp(ok);
        a.bind(fail);
        a.mov_ri32(Gp::R11, u32::from(TRAP_HOST));
        a.ret();
        a.bind(ok);
    }
    // Marshal internal Wasm ABI args into (Edi = k, Rsi = tok, Rdx = arg_bits).
    match ty.params.as_slice() {
        [] => {
            a.xor_rr(false, Gp::Rsi, Gp::Rsi);
            a.xor_rr(false, Gp::Rdx, Gp::Rdx);
        }
        [ValType::Ref(_)] => {
            a.mov_rr(true, Gp::Rsi, Gp::Rdi);
            a.xor_rr(false, Gp::Rdx, Gp::Rdx);
        }
        [ValType::I32] => {
            a.mov_rr(false, Gp::Rdx, Gp::Rdi);
            a.xor_rr(false, Gp::Rsi, Gp::Rsi);
        }
        [ValType::I64] => {
            a.mov_rr(true, Gp::Rdx, Gp::Rdi);
            a.xor_rr(false, Gp::Rsi, Gp::Rsi);
        }
        [ValType::F32] => {
            a.movd_rx(Gp::Rdx, Xmm::Xmm0);
            a.xor_rr(false, Gp::Rsi, Gp::Rsi);
        }
        [ValType::F64] => {
            a.movq_rx(Gp::Rdx, Xmm::Xmm0);
            a.xor_rr(false, Gp::Rsi, Gp::Rsi);
        }
        [ValType::Ref(_), ValType::I32] => {
            a.mov_rr(false, Gp::Rdx, Gp::Rsi);
            a.mov_rr(true, Gp::Rsi, Gp::Rdi);
        }
        [ValType::Ref(_), ValType::I64] | [ValType::Ref(_), ValType::Ref(_)] => {
            a.mov_rr(true, Gp::Rdx, Gp::Rsi);
            a.mov_rr(true, Gp::Rsi, Gp::Rdi);
        }
        [ValType::Ref(_), ValType::F32] => {
            a.movd_rx(Gp::Rdx, Xmm::Xmm0);
            a.mov_rr(true, Gp::Rsi, Gp::Rdi);
        }
        [ValType::Ref(_), ValType::F64] => {
            a.movq_rx(Gp::Rdx, Xmm::Xmm0);
            a.mov_rr(true, Gp::Rsi, Gp::Rdi);
        }
        other => return Err(format!("x64: unsupported import {k} params {other:?}")),
    }

    a.mov_ri32(
        Gp::Rdi,
        u32::try_from(k).map_err(|_| "import index overflow")?,
    );
    a.sub_ri(true, Gp::Rsp, 8);
    a.call_reloc(RelocTarget::Helper(HELPER_HOST_CALL));

    // Convert `Rax` (u64) to internal Wasm ABI return register (preserving R11d!).
    match ty.results.as_slice() {
        [] | [ValType::I64] | [ValType::Ref(_)] => {}
        [ValType::I32] => a.mov_rr(false, Gp::Rax, Gp::Rax), // zero-extend 32-bit
        [ValType::F32] => a.movd_xr(Xmm::Xmm0, Gp::Rax),
        [ValType::F64] => a.movq_xr(Xmm::Xmm0, Gp::Rax),
        other => return Err(format!("x64: unsupported import {k} results {other:?}")),
    }

    a.add_ri(true, Gp::Rsp, 8);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

/// Emits `wt_initialize` (`HELPER_INITIALIZE`), entered on guest stack (`rsp % 16 == 8`) with
/// `R15 = Ctx*`, `R14 = mem_base`, `R13 = mem_len`.
pub fn emit_helper_initialize(
    module: &X64Module,
    layout: &CtxLayout,
    tables: &RuntimeTables,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(256);
    let lbl_trap_table_oob = a.new_label();
    let lbl_trap_oob = a.new_label();
    let lbl_trap_alloc = a.new_label();
    let lbl_trap_null = a.new_label();
    let mut need_table_oob = false;
    let mut need_oob = false;
    let mut need_alloc_trap = false;
    let mut need_null_trap = false;

    // 1. Initialize all non-folded globals in Ctx.
    let mut v128_iter = tables.v128_global_inits.iter().peekable();
    for (k, &init) in module.global_inits.iter().enumerate() {
        if module.global_consts[k].is_some() {
            continue;
        }
        let off = layout.global_offs[k];
        match init {
            X64ConstVal::I32(v) => {
                a.mov_ri32(Gp::Rax, v as u32);
                a.mov_mr(false, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::I64(v) => {
                a.mov_ri64(Gp::Rax, v as u64);
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::F32(bits) => {
                a.mov_ri32(Gp::Rax, bits);
                a.mov_mr(false, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::F64(bits) => {
                a.mov_ri64(Gp::Rax, bits);
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::RefNull => {
                a.xor_rr(false, Gp::Rax, Gp::Rax);
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::FuncRef(f) => {
                a.mov_ri64(Gp::Rax, u64::from(f) + 1);
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::I31(enc) => {
                a.mov_ri64(Gp::Rax, u64::from(enc));
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::ExternI31(enc) => {
                a.mov_ri64(
                    Gp::Rax,
                    super::super::module::GC_EXT_I31_TAG_HI | u64::from(enc),
                );
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::RuntimeGc => {
                // Zero-initialized now; evaluated by the GC const-expr section below.
                a.xor_rr(false, Gp::Rax, Gp::Rax);
                a.mov_mr(true, Mem::base_disp(Gp::R15, off), Gp::Rax);
            }
            X64ConstVal::V128(bytes) => {
                if bytes == [0u8; 16] {
                    a.xorps(Xmm::Xmm15, Xmm::Xmm15);
                } else {
                    let &(gk, ro_off) = v128_iter.next().expect("v128_global_inits mismatch");
                    debug_assert_eq!(gk, k);
                    a.movdqu_rip(Xmm::Xmm15, RelocTarget::Rodata(ro_off));
                }
                a.movdqu_mx(Mem::base_disp(Gp::R15, off), Xmm::Xmm15);
            }
        }
    }

    // 3. Explicit non-null initializers for dynamic tables (`table_inits` from function-references).
    for (&tbl, meta) in &module.dyn_tables {
        if meta.init_val != 0 && meta.min_len > 0 {
            let (desc_off, _, _) = layout.dyn_tables[&tbl];
            let lp = a.new_label();
            a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, desc_off));
            a.mov_ri64(Gp::Rax, meta.init_val);
            a.xor_rr(false, Gp::Rcx, Gp::Rcx);
            a.mov_ri32(Gp::Rdx, meta.min_len);
            a.bind(lp);
            a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::Rcx, 8, 0), Gp::Rax);
            a.add_ri(true, Gp::Rcx, 1);
            a.cmp_rr(true, Gp::Rcx, Gp::Rdx);
            a.jcc(Cond::B, lp);
        }
    }

    // 3-gc. Runtime GC constant-expression initializers (globals, table inits, GC elem segments).
    gc_rt::emit_gc_const_inits(
        &mut a,
        module,
        layout,
        lbl_trap_table_oob,
        lbl_trap_alloc,
        lbl_trap_null,
        &mut need_table_oob,
        &mut need_alloc_trap,
        &mut need_null_trap,
    )?;

    // 3a. Active element bounds checks using 64-bit unsigned arithmetic `(base + len) > table_len`.
    for &(table_len, base_u64, elem_len) in &module.active_elem_checks {
        if base_u64
            .checked_add(u64::from(elem_len))
            .is_none_or(|end| end > u64::from(table_len))
        {
            need_table_oob = true;
            a.jmp(lbl_trap_table_oob);
        }
    }
    // 3b. Active element segments targeting dynamic tables (bounds-checked + copied into `Ctx` table buffer).
    for &(tbl, dst_off, ro_off, elem_len) in &tables.active_dyn_elem_inits {
        let (desc_off, min_len, _) = layout.dyn_tables[&tbl];
        if dst_off
            .checked_add(u64::from(elem_len))
            .is_none_or(|end| end > u64::from(min_len))
        {
            need_table_oob = true;
            a.jmp(lbl_trap_table_oob);
            continue;
        }
        if elem_len > 0 {
            let lp = a.new_label();
            a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, desc_off));
            if dst_off > 0 {
                a.mov_ri64(Gp::Rax, dst_off * 8);
                a.add_rr(true, Gp::Rdi, Gp::Rax);
            }
            a.lea_rip(Gp::Rsi, RelocTarget::Rodata(ro_off));
            a.xor_rr(false, Gp::Rcx, Gp::Rcx);
            a.mov_ri32(Gp::Rdx, elem_len);
            a.bind(lp);
            a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::Rcx, 4, 0));
            a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::Rcx, 8, 0), Gp::Rax);
            a.add_ri(true, Gp::Rcx, 1);
            a.cmp_rr(true, Gp::Rcx, Gp::Rdx);
            a.jcc(Cond::B, lp);
        }
    }
    // 3c. Mark active/declarative element & active data segments implicitly dropped per Wasm spec.
    if let Some(elem_drop_off) = layout.elem_dropped_off {
        for (ei, seg) in module.elem_segs.iter().enumerate() {
            if !seg.is_passive {
                a.mov_mi8(Mem::base_disp(Gp::R15, elem_drop_off + (ei as i32)), 1);
            }
        }
    }
    if let Some(data_drop_off) = layout.data_dropped_off {
        for &(_, _, di) in &module.active_data_segs {
            a.mov_mi8(Mem::base_disp(Gp::R15, data_drop_off + (di as i32)), 1);
        }
    }

    // 4. Active data segments in declaration order:
    //    Check `mem_off + (len as u64) > mem_len` FIRST (even when `len == 0`!),
    //    then copy ONLY if `len > 0` so `base == NULL` is never dereferenced.
    for &(mem_idx, mem_off, ro_off, seg_len) in &tables.data_segs {
        need_oob = true;
        let Some(end) = mem_off.checked_add(u64::from(seg_len)) else {
            a.jmp(lbl_trap_oob);
            continue;
        };
        if mem_idx == 0 {
            a.mov_ri64(Gp::Rax, end);
            a.cmp_rr(true, Gp::Rax, Gp::R13);
            a.jcc(Cond::A, lbl_trap_oob);
            if seg_len > 0 {
                a.mov_ri64(Gp::Rdi, mem_off);
                a.add_rr(true, Gp::Rdi, Gp::R14);
                a.lea_rip(Gp::Rsi, RelocTarget::Rodata(ro_off));
                a.mov_ri64(Gp::Rcx, u64::from(seg_len));
                a.rep_movsb();
            }
        } else {
            let desc_off = layout.mem_desc_off(mem_idx);
            a.mov_ri64(Gp::Rax, end);
            a.cmp_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, desc_off + 8));
            a.jcc(Cond::A, lbl_trap_oob);
            if seg_len > 0 {
                a.mov_ri64(Gp::Rdi, mem_off);
                a.add_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, desc_off));
                a.lea_rip(Gp::Rsi, RelocTarget::Rodata(ro_off));
                a.mov_ri64(Gp::Rcx, u64::from(seg_len));
                a.rep_movsb();
            }
        }
    }

    // 4b. Load pinned global(s) into R12 (and R13 when `pinned_global_2` is set on fixed-size
    //     memories) AFTER active data segment bounds checks have consumed `R13 = mem_len`.
    emit_pinned_load(&mut a, module, layout);

    // 5. Optional start function (defined or imported `wt_import{k}` via `RelocTarget::Func`).
    if let Some(start_idx) = module.start {
        a.sub_ri(true, Gp::Rsp, 8);
        if let Some(ref gc) = layout.gc {
            a.lea(true, Gp::Rax, Mem::base_disp(Gp::Rsp, -8));
            a.mov_mr(
                true,
                Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
                Gp::Rax,
            );
        }
        a.call_reloc(RelocTarget::Func(start_idx));
        if let Some(ref gc) = layout.gc {
            a.xor_rr(false, Gp::Rax, Gp::Rax);
            a.mov_mr(
                true,
                Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
                Gp::Rax,
            );
        }
        a.add_ri(true, Gp::Rsp, 8);
        a.ret();
    } else {
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();
    }

    if need_table_oob {
        a.bind(lbl_trap_table_oob);
        a.mov_ri32(Gp::R11, u32::from(TRAP_TABLE_OOB));
        a.ret();
    }
    if need_oob {
        a.bind(lbl_trap_oob);
        a.mov_ri32(Gp::R11, u32::from(TRAP_OOB));
        a.ret();
    }
    if need_alloc_trap {
        a.bind(lbl_trap_alloc);
        a.mov_ri32(Gp::R11, u32::from(TRAP_ALLOC_FAILED));
        a.ret();
    }
    if need_null_trap {
        a.bind(lbl_trap_null);
        a.mov_ri32(Gp::R11, u32::from(crate::x64::TRAP_INDIRECT_CALL));
        a.ret();
    }

    a.finish_labels()?;
    Ok(a)
}

/// Shared helper `HELPER_READ_GLOBAL(ctx [rdi], np [rsi], nl [rdx], val_out [rcx], kind_out [r8]) -> i32`.
/// Table-driven over `.rodata` 24-byte descriptors:
///   `+0: i32 name_rel_off, +4: u32 name_len, +8: u8 kind, +9: u8 is_const, +12: i32 ctx_off, +16: u64 const_bits`.
pub fn emit_helper_read_global(tables: &RuntimeTables) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(256);
    if tables.get_global_count == 0 {
        a.mov_ri32(Gp::Rax, 1);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    }

    let lbl_missing = a.new_label();
    let lbl_np_ok = a.new_label();
    let lbl_loop = a.new_label();
    let lbl_cmp = a.new_label();
    let lbl_next = a.new_label();
    let lbl_found = a.new_label();
    let lbl_live = a.new_label();
    let lbl_load64 = a.new_label();
    let lbl_have_val = a.new_label();
    let lbl_skip_val = a.new_label();
    let lbl_skip_kind = a.new_label();

    // (np == NULL && nl > 0) -> 1; (np == NULL && nl == 0) legally matches "" without deref!
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_np_ok);
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_missing);
    a.bind(lbl_np_ok);

    // Save Rbx, Rbp, R12 (`24 B` — leaf, no calls).
    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);

    a.lea_rip(Gp::Rbx, RelocTarget::Rodata(tables.get_global_table_off));
    a.mov_rr(true, Gp::Rbp, Gp::Rbx);
    a.mov_ri32(Gp::R9, tables.get_global_count);

    a.bind(lbl_loop);
    a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::Rbp, 4)); // name_len (zero-ext to 64-bit)
    a.cmp_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::Ne, lbl_next);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_found);

    a.movsxd_rm(Gp::R11, Mem::base_disp(Gp::Rbp, 0));
    a.add_rr(true, Gp::R11, Gp::Rbx);
    a.xor_rr(false, Gp::R10, Gp::R10);
    a.bind(lbl_cmp);
    a.movzx_rm8(false, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::R10, 1, 0));
    a.movzx_rm8(false, Gp::R12, Mem::indexed(Gp::R11, Gp::R10, 1, 0));
    a.cmp_rr(false, Gp::Rax, Gp::R12);
    a.jcc(Cond::Ne, lbl_next);
    a.add_ri(true, Gp::R10, 1);
    a.cmp_rr(true, Gp::R10, Gp::Rdx);
    a.jcc(Cond::B, lbl_cmp);
    a.jmp(lbl_found);

    a.bind(lbl_next);
    a.add_ri(true, Gp::Rbp, 24);
    a.sub_ri(false, Gp::R9, 1);
    a.jcc(Cond::Ne, lbl_loop);

    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.bind(lbl_missing);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.bind(lbl_found);
    // r9d = kind, r10d = is_const
    a.movzx_rm8(false, Gp::R9, Mem::base_disp(Gp::Rbp, 8));
    a.movzx_rm8(false, Gp::R10, Mem::base_disp(Gp::Rbp, 9));
    a.test_rr(false, Gp::R10, Gp::R10);
    a.jcc(Cond::E, lbl_live);
    // Folded constant (already stored 32-bit zero-extended for I32/F32, 0 for RefNull).
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rbp, 16));
    a.jmp(lbl_have_val);

    a.bind(lbl_live);
    a.movsxd_rm(Gp::R10, Mem::base_disp(Gp::Rbp, 12)); // ctx_off
    // kind == 0 (I32) or kind == 2 (F32) => 32-bit zero-extended load; else 64-bit load.
    let lbl_load32 = a.new_label();
    a.cmp_ri(false, Gp::R9, 0);
    a.jcc(Cond::E, lbl_load32);
    a.cmp_ri(false, Gp::R9, 2);
    a.jcc(Cond::Ne, lbl_load64);
    a.bind(lbl_load32);
    a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::Rdi, Gp::R10, 1, 0));
    a.jmp(lbl_have_val);
    a.bind(lbl_load64);
    a.mov_rm(true, Gp::Rax, Mem::indexed(Gp::Rdi, Gp::R10, 1, 0));

    a.bind(lbl_have_val);
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_skip_val);
    a.mov_mr(true, Mem::base(Gp::Rcx), Gp::Rax);
    a.bind(lbl_skip_val);
    a.test_rr(true, Gp::R8, Gp::R8);
    a.jcc(Cond::E, lbl_skip_kind);
    a.mov_mr8(Mem::base(Gp::R8), Gp::R9);
    a.bind(lbl_skip_kind);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

/// Wasm `memory.atomic.wait32/wait64`:
/// `Rdi = host_ptr`, `Rsi = expected (u64)`, `Rdx = timeout_ns (i64)`, `Rcx = is_64 (0|1)`
/// -> `Rax = 0 (notified) | 1 (not-equal) | 2 (timed out)`.
pub(super) fn emit_helper_atomic_wait() -> Result<Asm, String> {
    const SYS_FUTEX: u32 = 202;
    const FUTEX_WAIT_PRIVATE: u32 = 128;
    let mut a = Asm::with_capacity(192);
    let lbl_check_val = a.new_label();
    let lbl_check_32 = a.new_label();
    let lbl_val_ok = a.new_label();
    let lbl_inf = a.new_label();
    let lbl_wait_lp = a.new_label();
    let lbl_lp_32 = a.new_label();
    let lbl_do_futex = a.new_label();
    let lbl_notified = a.new_label();
    let lbl_not_eq = a.new_label();
    let lbl_timeout = a.new_label();
    let lbl_ret = a.new_label();

    // 24-byte local frame (8B return addr + 24B = 32B, 16-byte aligned):
    //   [rsp+0]  = timespec.tv_sec
    //   [rsp+8]  = timespec.tv_nsec
    //   [rsp+16] = timespec pointer (rsp if timeout > 0, else 0)
    a.sub_ri(true, Gp::Rsp, 24);
    a.mov_rr(true, Gp::R8, Gp::Rsi); // R8 = expected
    a.mov_rr(false, Gp::R9, Gp::Rcx); // R9 = is_64

    // Initial value check before touching timeout.
    a.bind(lbl_check_val);
    a.test_rr(false, Gp::R9, Gp::R9);
    a.jcc(Cond::E, lbl_check_32);
    a.cmp_rm(true, Gp::R8, Mem::base(Gp::Rdi));
    a.jcc(Cond::Ne, lbl_not_eq);
    a.jmp(lbl_val_ok);
    a.bind(lbl_check_32);
    a.cmp_rm(false, Gp::R8, Mem::base(Gp::Rdi));
    a.jcc(Cond::Ne, lbl_not_eq);

    a.bind(lbl_val_ok);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_timeout); // timeout == 0 -> immediate timeout (2)
    a.jcc(Cond::L, lbl_inf); // timeout < 0 -> infinite wait
    // timeout > 0: split into (tv_sec, tv_nsec) = timeout / 1_000_000_000, % 1_000_000_000.
    a.mov_rr(true, Gp::Rax, Gp::Rdx);
    a.xor_rr(false, Gp::Rdx, Gp::Rdx);
    a.mov_ri64(Gp::R10, 1_000_000_000);
    a.div_r(true, Gp::R10);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 0), Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::Rdx);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::Rsp);
    a.jmp(lbl_wait_lp);

    a.bind(lbl_inf);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::Rax);

    a.bind(lbl_wait_lp);
    a.test_rr(false, Gp::R9, Gp::R9);
    a.jcc(Cond::E, lbl_lp_32);
    a.cmp_rm(true, Gp::R8, Mem::base(Gp::Rdi));
    a.jcc(Cond::Ne, lbl_not_eq);
    a.jmp(lbl_do_futex);
    a.bind(lbl_lp_32);
    a.cmp_rm(false, Gp::R8, Mem::base(Gp::Rdi));
    a.jcc(Cond::Ne, lbl_not_eq);

    a.bind(lbl_do_futex);
    a.mov_ri32(Gp::Rsi, FUTEX_WAIT_PRIVATE);
    a.mov_rr(false, Gp::Rdx, Gp::R8); // low 32 bits of expected
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::Rsp, 16));
    a.mov_ri32(Gp::Rax, SYS_FUTEX);
    a.syscall();
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, lbl_notified);
    a.cmp_ri(true, Gp::Rax, -11); // EAGAIN
    a.jcc(Cond::E, lbl_not_eq);
    a.cmp_ri(true, Gp::Rax, -110); // ETIMEDOUT
    a.jcc(Cond::E, lbl_timeout);
    a.cmp_ri(true, Gp::Rax, -4); // EINTR
    a.jcc(Cond::E, lbl_wait_lp);
    a.jmp(lbl_not_eq);

    a.bind(lbl_notified);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.jmp(lbl_ret);
    a.bind(lbl_not_eq);
    a.mov_ri32(Gp::Rax, 1);
    a.jmp(lbl_ret);
    a.bind(lbl_timeout);
    a.mov_ri32(Gp::Rax, 2);

    a.bind(lbl_ret);
    a.add_ri(true, Gp::Rsp, 24);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Wasm `memory.atomic.notify`:
/// `Rdi = host_ptr`, `Rsi = count (u32)` -> `Rax = woken count (u32)`.
pub(super) fn emit_helper_atomic_notify() -> Result<Asm, String> {
    const SYS_FUTEX: u32 = 202;
    const FUTEX_WAKE_PRIVATE: u32 = 129;
    let mut a = Asm::with_capacity(64);
    let lbl_zero = a.new_label();
    a.mov_rr(false, Gp::Rdx, Gp::Rsi); // zero-ext u32 count
    a.test_rr(false, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_zero);
    // Clamp count > i32::MAX to i32::MAX so Linux futex(FUTEX_WAKE) never returns EINVAL.
    a.mov_ri32(Gp::Rcx, i32::MAX as u32);
    a.cmp_rr(false, Gp::Rdx, Gp::Rcx);
    a.cmovcc(Cond::A, false, Gp::Rdx, Gp::Rcx);
    a.mov_ri32(Gp::Rsi, FUTEX_WAKE_PRIVATE);
    a.xor_rr(false, Gp::R10, Gp::R10);
    a.mov_ri32(Gp::Rax, SYS_FUTEX);
    a.syscall();
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::L, lbl_zero);
    a.mov_rr(false, Gp::Rax, Gp::Rax);
    a.ret();
    a.bind(lbl_zero);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}
