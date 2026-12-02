//! wtime-aot Guest ABI 8 call dispatch, fixed exports, memory/global accessors,
//! and re-entrant `ActiveCall` exports.

use wtime_types::ValType;

use super::super::asm::{Asm, Cond, Gp, Mem, RelocTarget, Xmm};
use super::super::lower::TargetIsa;
use super::super::module::X64Module;
use super::super::{
    CtxLayout, HELPER_GROW_CORE, HELPER_READ_GLOBAL, INTERNAL_EXN_SIGNAL, MAX_ACTIVE_REENTRY_DEPTH,
    OFF_ACTIVE_DEPTH, OFF_ACTIVE_GUEST_RSP, OFF_CPU_HAS_CET_SS, OFF_GUARD_RESUME_PC,
    OFF_GUARD_RESUME_SP, OFF_GUEST_STACK_TOP, OFF_HOST_RSP, OFF_IN_CALL, OFF_MEM_BASE, OFF_MEM_LEN,
    OFF_STACK_FLOOR, RodataConsts, TRAP_CALL_STACK, TRAP_HOST, TRAP_UNREACHABLE,
    TRAP_UNSUPPORTED_ISA, gc_rt,
};
use super::{
    ExportValKind, RuntimeTables, RuntimeTestHooks, emit_pinned_load, emit_pinned_store,
    emit_rdsspq,
};

pub(super) fn emit_export_call_export(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    tables: &RuntimeTables,
    isa: TargetIsa,
    hooks: RuntimeTestHooks,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(512);
    let lbl_ret_missing = a.new_label();
    let lbl_ret_in_call = a.new_label();
    let lbl_in_call_rc = a.new_label();
    let lbl_np_ok = a.new_label();

    // Precedence (1): h == NULL -> return 3 (outs untouched).
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_ret_missing);

    // Precedence (2): ctx->in_call != 0 -> *trap_out = TRAP_HOST (19), return 2.
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_ret_in_call);

    // Precedence (3a): (np == NULL && nl > 0) -> return 3 (outs untouched).
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_np_ok);
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_ret_missing);
    a.bind(lbl_np_ok);

    if tables.call_export_count == 0 {
        a.bind(lbl_ret_missing);
        a.mov_ri32(Gp::Rax, 3);
        a.ret();

        a.bind(lbl_ret_in_call);
        a.test_rr(true, Gp::R9, Gp::R9);
        a.jcc(Cond::E, lbl_in_call_rc);
        a.mov_mi8(Mem::base(Gp::R9), TRAP_HOST);
        a.bind(lbl_in_call_rc);
        a.mov_ri32(Gp::Rax, 2);
        a.ret();

        a.finish_labels()?;
        return Ok(a);
    }

    // Push 6 callee-saved regs (48 B) + sub rsp, 56 => rsp % 16 == 0:
    //   [rsp + 0]  = host_mxcsr
    //   [rsp + 8]  = res_out (r8)
    //   [rsp + 16] = trap_out (r9)
    //   [rsp + 24] = h (rdi)
    //   [rsp + 32] = arg_bits (rcx)
    //   [rsp + 40] = ret_kind
    //   [rsp + 48] = pad
    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);
    a.push(Gp::R13);
    a.push(Gp::R14);
    a.push(Gp::R15);
    a.sub_ri(true, Gp::Rsp, 56);

    a.stmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::R8);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::R9);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 24), Gp::Rdi);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 32), Gp::Rcx);

    let lbl_loop = a.new_label();
    let lbl_cmp = a.new_label();
    let lbl_next = a.new_label();
    let lbl_found = a.new_label();
    let lbl_not_found_pop = a.new_label();
    let lbl_ret_pop = a.new_label();
    let lbl_no_cet = a.new_label();
    let lbl_trap_isa_pop = a.new_label();
    let lbl_isa_rc = a.new_label();

    // Precedence (3b): scan `.rodata` call_export_table (16 B entries):
    //   +0: i32 name_rel_off, +4: u32 name_len, +8: i32 fn_rel_off, +12: u8 arg_kind, +13: u8 ret_kind
    a.lea_rip(Gp::Rbx, RelocTarget::Rodata(tables.call_export_table_off));
    a.mov_rr(true, Gp::Rbp, Gp::Rbx);
    a.mov_ri32(Gp::R10, tables.call_export_count);

    a.bind(lbl_loop);
    a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::Rbp, 4));
    a.cmp_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::Ne, lbl_next);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_found);

    a.movsxd_rm(Gp::R11, Mem::base_disp(Gp::Rbp, 0));
    a.add_rr(true, Gp::R11, Gp::Rbx);
    a.xor_rr(false, Gp::R8, Gp::R8);
    a.bind(lbl_cmp);
    a.movzx_rm8(false, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::R8, 1, 0));
    a.movzx_rm8(false, Gp::Rcx, Mem::indexed(Gp::R11, Gp::R8, 1, 0));
    a.cmp_rr(false, Gp::Rax, Gp::Rcx);
    a.jcc(Cond::Ne, lbl_next);
    a.add_ri(true, Gp::R8, 1);
    a.cmp_rr(true, Gp::R8, Gp::Rdx);
    a.jcc(Cond::B, lbl_cmp);
    a.jmp(lbl_found);

    a.bind(lbl_next);
    a.add_ri(true, Gp::Rbp, 16);
    a.sub_ri(false, Gp::R10, 1);
    a.jcc(Cond::Ne, lbl_loop);
    a.jmp(lbl_not_found_pop);

    // Export matched at [rbp]!
    a.bind(lbl_found);
    a.mov_rm(true, Gp::R15, Mem::base_disp(Gp::Rsp, 24)); // Ctx*
    a.movzx_rm8(false, Gp::R10, Mem::base_disp(Gp::Rbp, 12)); // arg_kind
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rbp, 13)); // ret_kind
    a.mov_mr(false, Mem::base_disp(Gp::Rsp, 40), Gp::Rax);
    a.movsxd_rm(Gp::Rax, Mem::base_disp(Gp::Rbp, 8));
    a.add_rr(true, Gp::Rbx, Gp::Rax); // rbx = target function vaddr

    // Precedence (4): CET SHSTK check STRICTLY AFTER export resolution!
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::R15, OFF_CPU_HAS_CET_SS));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, lbl_no_cet);
    emit_rdsspq(&mut a, Gp::Rax, hooks.rdssp);
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_trap_isa_pop);
    a.bind(lbl_no_cet);

    // Enter guest context.
    a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 1);
    a.mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
    a.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
    emit_pinned_load(&mut a, module, layout);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_RSP), Gp::Rsp);

    // Marshal arg_bits from [rsp + 32] BEFORE switching rsp!
    let lbl_arg_i32 = a.new_label();
    let lbl_arg_i64 = a.new_label();
    let lbl_arg_f32 = a.new_label();
    let lbl_arg_f64 = a.new_label();
    let lbl_arg_done = a.new_label();
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 32));
    a.test_rr(false, Gp::R10, Gp::R10);
    a.jcc(Cond::E, lbl_arg_done);
    a.cmp_ri(false, Gp::R10, ExportValKind::I32 as i32);
    a.jcc(Cond::E, lbl_arg_i32);
    a.cmp_ri(false, Gp::R10, ExportValKind::I64OrRef as i32);
    a.jcc(Cond::E, lbl_arg_i64);
    a.cmp_ri(false, Gp::R10, ExportValKind::F32 as i32);
    a.jcc(Cond::E, lbl_arg_f32);
    a.jmp(lbl_arg_f64);

    a.bind(lbl_arg_i32);
    a.mov_rr(false, Gp::Rdi, Gp::Rcx); // 32-bit zero-ext
    a.jmp(lbl_arg_done);

    a.bind(lbl_arg_i64);
    a.mov_rr(true, Gp::Rdi, Gp::Rcx);
    a.jmp(lbl_arg_done);

    a.bind(lbl_arg_f32);
    a.movd_xr(Xmm::Xmm0, Gp::Rcx);
    a.jmp(lbl_arg_done);

    a.bind(lbl_arg_f64);
    a.movq_xr(Xmm::Xmm0, Gp::Rcx);

    let lbl_guard_oob = a.new_label();
    a.bind(lbl_arg_done);
    if layout.use_guard_pages {
        a.lea_rip_label(Gp::Rdx, lbl_guard_oob);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rdx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP), Gp::Rsp);
    }
    a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP));
    a.mov_mr(true, Mem::base_disp(Gp::Rdx, -8), Gp::Rsp);
    a.lea(true, Gp::Rsp, Mem::base_disp(Gp::Rdx, -16));
    if let Some(ref gc) = layout.gc {
        a.lea(true, Gp::Rax, Mem::base_disp(Gp::Rsp, -8));
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
            Gp::Rax,
        );
    }
    a.ldmxcsr_rip(RelocTarget::Rodata(ro.mxcsr_wasm));
    a.call_reg(Gp::Rbx);

    // Return to host stack, sync pinned global, clear in_call, restore host MXCSR (preserve Rax, Xmm0, R11d!).
    if let Some(ref gc) = layout.gc {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
            Gp::Rcx,
        );
    }
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP));
    a.mov_rm(true, Gp::Rsp, Mem::base_disp(Gp::Rcx, -8));
    if layout.use_guard_pages {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
    }
    emit_pinned_store(&mut a, module, layout);
    a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 0);
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));

    let lbl_trapped = a.new_label();
    a.test_rr(false, Gp::R11, Gp::R11);
    a.jcc(Cond::Ne, lbl_trapped);

    // Unpack return value based on ret_kind in [rsp + 40].
    let lbl_ret_void = a.new_label();
    let lbl_ret_i32 = a.new_label();
    let lbl_ret_f32 = a.new_label();
    let lbl_ret_f64 = a.new_label();
    let lbl_ret_store = a.new_label();
    let lbl_ret_ok = a.new_label();
    a.mov_rm(false, Gp::Rcx, Mem::base_disp(Gp::Rsp, 40));
    a.test_rr(false, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_ret_void);
    a.cmp_ri(false, Gp::Rcx, ExportValKind::I32 as i32);
    a.jcc(Cond::E, lbl_ret_i32);
    a.cmp_ri(false, Gp::Rcx, ExportValKind::I64OrRef as i32);
    a.jcc(Cond::E, lbl_ret_store);
    a.cmp_ri(false, Gp::Rcx, ExportValKind::F32 as i32);
    a.jcc(Cond::E, lbl_ret_f32);
    a.jmp(lbl_ret_f64);

    a.bind(lbl_ret_void);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.jmp(lbl_ret_store);

    a.bind(lbl_ret_i32);
    a.mov_rr(false, Gp::Rax, Gp::Rax); // 32-bit zero-ext
    a.jmp(lbl_ret_store);

    a.bind(lbl_ret_f32);
    a.movd_rx(Gp::Rax, Xmm::Xmm0);
    a.jmp(lbl_ret_store);

    a.bind(lbl_ret_f64);
    a.movq_rx(Gp::Rax, Xmm::Xmm0);

    a.bind(lbl_ret_store);
    a.mov_rm(true, Gp::R8, Mem::base_disp(Gp::Rsp, 8));
    a.test_rr(true, Gp::R8, Gp::R8);
    a.jcc(Cond::E, lbl_ret_ok);
    a.mov_mr(true, Mem::base(Gp::R8), Gp::Rax);
    a.bind(lbl_ret_ok);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.jmp(lbl_ret_pop);

    // Trap path (res_out left untouched!).
    if layout.use_guard_pages {
        a.bind(lbl_guard_oob);
        if isa.has_avx2 || isa.has_avx512 {
            a.vzeroupper();
        }
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
        if let Some(ref gc) = layout.gc {
            a.mov_mr(
                true,
                Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
                Gp::Rcx,
            );
        }
        emit_pinned_store(&mut a, module, layout);
        a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 0);
        a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));
    }
    let lbl_trap_rc = a.new_label();
    a.bind(lbl_trapped);
    a.mov_ri32(Gp::Rax, u32::from(TRAP_UNREACHABLE));
    a.cmp_ri(false, Gp::R11, i32::from(INTERNAL_EXN_SIGNAL));
    a.cmovcc(Cond::E, false, Gp::R11, Gp::Rax);
    a.mov_rm(true, Gp::R9, Mem::base_disp(Gp::Rsp, 16));
    a.test_rr(true, Gp::R9, Gp::R9);
    a.jcc(Cond::E, lbl_trap_rc);
    a.mov_mr8(Mem::base(Gp::R9), Gp::R11);
    a.bind(lbl_trap_rc);
    a.mov_ri32(Gp::Rax, 1);
    a.mov_ri32(Gp::Rcx, 2);
    a.cmp_ri(false, Gp::R11, i32::from(TRAP_HOST));
    a.cmovcc(Cond::E, false, Gp::Rax, Gp::Rcx);
    a.jmp(lbl_ret_pop);

    a.bind(lbl_trap_isa_pop);
    a.mov_rm(true, Gp::R9, Mem::base_disp(Gp::Rsp, 16));
    a.test_rr(true, Gp::R9, Gp::R9);
    a.jcc(Cond::E, lbl_isa_rc);
    a.mov_mi8(Mem::base(Gp::R9), TRAP_UNSUPPORTED_ISA);
    a.bind(lbl_isa_rc);
    a.mov_ri32(Gp::Rax, 1);
    a.jmp(lbl_ret_pop);

    a.bind(lbl_not_found_pop);
    a.mov_ri32(Gp::Rax, 3);

    a.bind(lbl_ret_pop);
    a.add_ri(true, Gp::Rsp, 56);
    a.pop(Gp::R15);
    a.pop(Gp::R14);
    a.pop(Gp::R13);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.ret();

    // Early-return stubs (before push).
    a.bind(lbl_ret_missing);
    a.mov_ri32(Gp::Rax, 3);
    a.ret();

    a.bind(lbl_ret_in_call);
    a.test_rr(true, Gp::R9, Gp::R9);
    a.jcc(Cond::E, lbl_in_call_rc);
    a.mov_mi8(Mem::base(Gp::R9), TRAP_HOST);
    a.bind(lbl_in_call_rc);
    a.mov_ri32(Gp::Rax, 2);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

fn find_fixed_export(module: &X64Module, name: &str, expect_param: Option<ValType>) -> Option<u32> {
    let (_, fi) = module.exported_funcs.iter().find(|(n, _)| n == name)?;
    let fty = module.func_type(*fi)?;
    let ok_p = match expect_param {
        Some(p) => fty.params.as_slice() == [p],
        None => fty.params.is_empty(),
    };
    if ok_p && fty.results.as_slice() == [ValType::I32] {
        u32::try_from(*fi).ok()
    } else {
        None
    }
}

/// Emits top-level `wtime_aot_call_allocate`, `wtime_aot_call_reset`, or `wtime_aot_call_finish_invocation`.
pub(super) fn emit_export_call_fixed(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    export_name: &str,
    has_i32_arg: bool,
    isa: TargetIsa,
    hooks: RuntimeTestHooks,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(256);
    let expect_param = has_i32_arg.then_some(ValType::I32);
    // Precedence (1): missing/incompatible export -> return 3 (outs untouched).
    let Some(target_fn) = find_fixed_export(module, export_name, expect_param) else {
        a.mov_ri32(Gp::Rax, 3);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    };

    // SysV args:
    //   has_i32_arg == true:  (h: Rdi, arg: Esi, res_out: Rdx, trap_out: Rcx)
    //   has_i32_arg == false: (h: Rdi, res_out: Rsi, trap_out: Rdx)
    let (res_reg, trap_reg) = if has_i32_arg {
        (Gp::Rdx, Gp::Rcx)
    } else {
        (Gp::Rsi, Gp::Rdx)
    };

    let lbl_fail_host = a.new_label();
    let lbl_fail_host_rc = a.new_label();
    let lbl_no_cet = a.new_label();
    let lbl_fail_isa = a.new_label();
    let lbl_fail_isa_rc = a.new_label();
    let lbl_trapped = a.new_label();
    let lbl_trap_rc = a.new_label();
    let lbl_ret_ok = a.new_label();
    let lbl_ret_pop = a.new_label();

    // Precedence (2): h == NULL or ctx->in_call != 0 -> *trap_out = TRAP_HOST (19), return 2.
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_fail_host);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_fail_host);

    // Precedence (3): CET SHSTK active -> *trap_out = TRAP_UNSUPPORTED_ISA (22), return 1.
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_CPU_HAS_CET_SS));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, lbl_no_cet);
    emit_rdsspq(&mut a, Gp::Rax, hooks.rdssp);
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_fail_isa);
    a.bind(lbl_no_cet);

    // Push 6 callee-saved regs (48 B) + sub rsp, 56 => rsp % 16 == 0:
    //   [rsp + 0]  = host_mxcsr
    //   [rsp + 8]  = res_out
    //   [rsp + 16] = trap_out
    //   [rsp + 24] = h
    //   [rsp + 32] = arg (if has_i32_arg)
    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);
    a.push(Gp::R13);
    a.push(Gp::R14);
    a.push(Gp::R15);
    a.sub_ri(true, Gp::Rsp, 56);

    a.stmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), res_reg);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), trap_reg);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 24), Gp::Rdi);
    if has_i32_arg {
        a.mov_mr(false, Mem::base_disp(Gp::Rsp, 32), Gp::Rsi);
    }

    a.mov_rr(true, Gp::R15, Gp::Rdi);
    a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 1);
    a.mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
    a.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
    emit_pinned_load(&mut a, module, layout);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_RSP), Gp::Rsp);

    let lbl_guard_oob = a.new_label();
    if has_i32_arg {
        a.mov_rr(false, Gp::Rdi, Gp::Rsi); // zero-ext 32-bit arg BEFORE switching rsp
    }
    if layout.use_guard_pages {
        a.lea_rip_label(Gp::Rax, lbl_guard_oob);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP), Gp::Rsp);
    }
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP));
    a.mov_mr(true, Mem::base_disp(Gp::Rax, -8), Gp::Rsp);
    a.lea(true, Gp::Rsp, Mem::base_disp(Gp::Rax, -16));
    if let Some(ref gc) = layout.gc {
        a.lea(true, Gp::Rax, Mem::base_disp(Gp::Rsp, -8));
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
            Gp::Rax,
        );
    }
    a.ldmxcsr_rip(RelocTarget::Rodata(ro.mxcsr_wasm));
    a.call_reloc(RelocTarget::Func(target_fn));

    // Return to host stack, sync pinned global, clear in_call, restore host MXCSR (preserve Rax & R11d!).
    if let Some(ref gc) = layout.gc {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
            Gp::Rcx,
        );
    }
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP));
    a.mov_rm(true, Gp::Rsp, Mem::base_disp(Gp::Rcx, -8));
    if layout.use_guard_pages {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
    }
    emit_pinned_store(&mut a, module, layout);
    a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 0);
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));

    a.test_rr(false, Gp::R11, Gp::R11);
    a.jcc(Cond::Ne, lbl_trapped);

    a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rsp, 8));
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ret_ok);
    a.mov_mr(false, Mem::base(Gp::Rdx), Gp::Rax); // 32-bit *res_out = eax
    a.bind(lbl_ret_ok);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.jmp(lbl_ret_pop);

    if layout.use_guard_pages {
        a.bind(lbl_guard_oob);
        if isa.has_avx2 || isa.has_avx512 {
            a.vzeroupper();
        }
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
        if let Some(ref gc) = layout.gc {
            a.mov_mr(
                true,
                Mem::base_disp(Gp::R15, gc.gc_state_off + gc_rt::GC_OFF_WALK_STOP_RSP),
                Gp::Rcx,
            );
        }
        emit_pinned_store(&mut a, module, layout);
        a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 0);
        a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));
    }
    a.bind(lbl_trapped);
    a.mov_ri32(Gp::Rax, u32::from(TRAP_UNREACHABLE));
    a.cmp_ri(false, Gp::R11, i32::from(INTERNAL_EXN_SIGNAL));
    a.cmovcc(Cond::E, false, Gp::R11, Gp::Rax);
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 16));
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_trap_rc);
    a.mov_mr8(Mem::base(Gp::Rcx), Gp::R11);
    a.bind(lbl_trap_rc);
    a.mov_ri32(Gp::Rax, 1);
    a.mov_ri32(Gp::Rcx, 2);
    a.cmp_ri(false, Gp::R11, i32::from(TRAP_HOST));
    a.cmovcc(Cond::E, false, Gp::Rax, Gp::Rcx);

    a.bind(lbl_ret_pop);
    a.add_ri(true, Gp::Rsp, 56);
    a.pop(Gp::R15);
    a.pop(Gp::R14);
    a.pop(Gp::R13);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.ret();

    // Pre-push error stubs.
    a.bind(lbl_fail_host);
    a.test_rr(true, trap_reg, trap_reg);
    a.jcc(Cond::E, lbl_fail_host_rc);
    a.mov_mi8(Mem::base(trap_reg), TRAP_HOST);
    a.bind(lbl_fail_host_rc);
    a.mov_ri32(Gp::Rax, 2);
    a.ret();

    a.bind(lbl_fail_isa);
    a.test_rr(true, trap_reg, trap_reg);
    a.jcc(Cond::E, lbl_fail_isa_rc);
    a.mov_mi8(Mem::base(trap_reg), TRAP_UNSUPPORTED_ISA);
    a.bind(lbl_fail_isa_rc);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_mem_data() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(64);
    let lbl_null = a.new_label();
    let lbl_null_s1 = a.new_label();
    let lbl_done = a.new_label();
    let lbl_s1 = a.new_label();

    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_null);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_null);
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_s1);
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_MEM_BASE));
    a.mov_mr(true, Mem::base(Gp::Rsi), Gp::Rax);
    a.bind(lbl_s1);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_done);
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_MEM_LEN));
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::Rax);
    a.jmp(lbl_done);

    a.bind(lbl_null);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_null_s1);
    a.mov_mr(true, Mem::base(Gp::Rsi), Gp::Rax);
    a.bind(lbl_null_s1);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_done);
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::Rax);

    a.bind(lbl_done);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_mem_grow() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(64);
    let lbl_fail = a.new_label();

    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_fail);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_fail);

    // Save R13 & R15 (16 B) + sub rsp, 8 => rsp % 16 == 0; leaves R14 completely untouched!
    a.push(Gp::R13);
    a.push(Gp::R15);
    a.sub_ri(true, Gp::Rsp, 8);
    a.mov_rr(true, Gp::R15, Gp::Rdi);
    a.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
    a.mov_rr(true, Gp::Rdi, Gp::Rsi); // full 64-bit delta!
    a.call_reloc(RelocTarget::Helper(HELPER_GROW_CORE));
    a.add_ri(true, Gp::Rsp, 8);
    a.pop(Gp::R15);
    a.pop(Gp::R13);
    a.ret();

    a.bind(lbl_fail);
    a.mov_ri64(Gp::Rax, u64::MAX);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_get_global() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(48);
    let lbl_missing = a.new_label();
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_missing);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_missing);
    a.jmp_reloc(RelocTarget::Helper(HELPER_READ_GLOBAL));
    a.bind(lbl_missing);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_set_global(tables: &RuntimeTables) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(192);
    if tables.set_global_count == 0 {
        a.mov_ri32(Gp::Rax, 1);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    }

    let lbl_fail = a.new_label();
    let lbl_np_ok = a.new_label();
    let lbl_loop = a.new_label();
    let lbl_cmp = a.new_label();
    let lbl_next = a.new_label();
    let lbl_found = a.new_label();
    let lbl_store64 = a.new_label();
    let lbl_done = a.new_label();

    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_fail);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_fail);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_np_ok);
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_fail);
    a.bind(lbl_np_ok);

    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);

    // Table entry (16 B): +0: i32 name_rel_off, +4: u32 name_len, +8: i32 ctx_off, +12: u8 is64
    a.lea_rip(Gp::Rbx, RelocTarget::Rodata(tables.set_global_table_off));
    a.mov_rr(true, Gp::Rbp, Gp::Rbx);
    a.mov_ri32(Gp::R9, tables.set_global_count);

    a.bind(lbl_loop);
    a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::Rbp, 4));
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
    a.add_ri(true, Gp::Rbp, 16);
    a.sub_ri(false, Gp::R9, 1);
    a.jcc(Cond::Ne, lbl_loop);

    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.bind(lbl_fail);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.bind(lbl_found);
    a.movsxd_rm(Gp::R10, Mem::base_disp(Gp::Rbp, 8)); // ctx_off
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rbp, 12)); // is64
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_store64);
    a.mov_mr(false, Mem::indexed(Gp::Rdi, Gp::R10, 1, 0), Gp::Rcx); // 32-bit store for I32/F32
    a.jmp(lbl_done);
    a.bind(lbl_store64);
    a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::R10, 1, 0), Gp::Rcx); // 64-bit store for I64/F64/Ref

    a.bind(lbl_done);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_active_mem_data() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(80);
    let lbl_null = a.new_label();
    let lbl_null_s1 = a.new_label();
    let lbl_done = a.new_label();
    let lbl_s1 = a.new_label();

    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_null);
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rdi, 0)); // ac->ctx
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_null);

    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_s1);
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rdi, 8)); // ac->mem
    a.mov_mr(true, Mem::base(Gp::Rsi), Gp::Rax);
    a.bind(lbl_s1);

    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_done);
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rcx, OFF_MEM_LEN));
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::Rax);
    a.jmp(lbl_done);

    a.bind(lbl_null);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_null_s1);
    a.mov_mr(true, Mem::base(Gp::Rsi), Gp::Rax);
    a.bind(lbl_null_s1);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_done);
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::Rax);

    a.bind(lbl_done);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_active_fixed(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    export_name: &str,
    isa: TargetIsa,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(256);
    // Precedence (1): missing/incompatible export -> return 3 (outs untouched).
    let Some(target_fn) = find_fixed_export(module, export_name, Some(ValType::I32)) else {
        a.mov_ri32(Gp::Rax, 3);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    };

    // SysV args: (ac: Rdi, arg: Esi, res_out: Rdx, trap_out: Rcx)
    let lbl_fail_host = a.new_label();
    let lbl_fail_host_rc = a.new_label();
    let lbl_fail_stack = a.new_label();
    let lbl_fail_stack_rc = a.new_label();
    let lbl_trapped = a.new_label();
    let lbl_trap_rc = a.new_label();
    let lbl_ret_ok = a.new_label();
    let lbl_ret_pop = a.new_label();

    // Precedence (2): ac == NULL || ac->ctx == NULL || ctx->in_call == 0 -> TRAP_HOST (19), return 2.
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_fail_host);
    a.mov_rm(true, Gp::R8, Mem::base_disp(Gp::Rdi, 0)); // ctx
    a.test_rr(true, Gp::R8, Gp::R8);
    a.jcc(Cond::E, lbl_fail_host);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::R8, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, lbl_fail_host);

    // Precedence (3): active_depth >= 16 || suspended < stack_floor + 64 || suspended > guest_stack_top - 16
    // -> TRAP_CALL_STACK (8), return 1.
    a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::R8, OFF_ACTIVE_DEPTH));
    a.cmp_ri(false, Gp::Rax, MAX_ACTIVE_REENTRY_DEPTH as i32);
    a.jcc(Cond::Ae, lbl_fail_stack);

    a.mov_rm(true, Gp::R9, Mem::base_disp(Gp::R8, OFF_ACTIVE_GUEST_RSP));
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R8, OFF_STACK_FLOOR));
    a.add_ri(true, Gp::R10, 64);
    a.cmp_rr(true, Gp::R9, Gp::R10);
    a.jcc(Cond::B, lbl_fail_stack);

    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R8, OFF_GUEST_STACK_TOP));
    a.sub_ri(true, Gp::R10, 16);
    a.cmp_rr(true, Gp::R9, Gp::R10);
    a.jcc(Cond::A, lbl_fail_stack);

    // Push 6 callee-saved regs (48 B) + sub rsp, 40 => rsp % 16 == 0:
    //   [rsp + 0]  = host_mxcsr
    //   [rsp + 8]  = res_out (rdx)
    //   [rsp + 16] = trap_out (rcx)
    //   [rsp + 24] = arg (esi)
    //   [rsp + 32] = pad
    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);
    a.push(Gp::R13);
    a.push(Gp::R14);
    a.push(Gp::R15);
    a.sub_ri(true, Gp::Rsp, 40);

    a.stmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::Rdx);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::Rcx);
    a.mov_mr(false, Mem::base_disp(Gp::Rsp, 24), Gp::Rsi);

    // Explicitly reload R15 = ac->ctx and R14 = ac->mem (callback may have repurposed R14/R15!).
    a.mov_rm(true, Gp::R15, Mem::base_disp(Gp::Rdi, 0));
    a.mov_rm(true, Gp::R14, Mem::base_disp(Gp::Rdi, 8));
    a.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
    emit_pinned_load(&mut a, module, layout);

    // new_guest_rsp = (suspended & !15) - 32 (or -48 with GC stack chain node).
    a.mov_rm(true, Gp::Rbx, Mem::base_disp(Gp::R15, OFF_ACTIVE_GUEST_RSP));
    a.and_ri(true, Gp::Rbx, -16);
    a.sub_ri(true, Gp::Rbx, if layout.gc.is_some() { 48 } else { 32 });

    // Link record at [rbx + 0..16]: [0] = prev ctx->host_rsp, [8] = current host rsp.
    // With GC: [16] = prev gc_stack_chain, [24] = prev gc_walk_stop_rsp, [32] = paused outer ret_rsp.
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_HOST_RSP));
    a.mov_mr(true, Mem::base_disp(Gp::Rbx, 0), Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::Rbx, 8), Gp::Rsp);
    if let Some(ref gc) = layout.gc {
        let gc_off = gc.gc_state_off;
        let host_link_frame: i32 = if layout.use_guard_pages { 136 } else { 120 };
        a.mov_rm(
            true,
            Gp::Rax,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_STACK_CHAIN),
        );
        a.mov_mr(true, Mem::base_disp(Gp::Rbx, 16), Gp::Rax);
        a.mov_rm(
            true,
            Gp::Rax,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_WALK_STOP_RSP),
        );
        a.mov_mr(true, Mem::base_disp(Gp::Rbx, 24), Gp::Rax);
        a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_ACTIVE_GUEST_RSP));
        a.add_ri(true, Gp::Rax, host_link_frame + 16);
        a.mov_mr(true, Mem::base_disp(Gp::Rbx, 32), Gp::Rax);
        a.lea(true, Gp::Rax, Mem::base_disp(Gp::Rbx, 16));
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_STACK_CHAIN),
            Gp::Rax,
        );
        a.lea(true, Gp::Rax, Mem::base_disp(Gp::Rbx, -8));
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_WALK_STOP_RSP),
            Gp::Rax,
        );
    }

    // active_depth += 1; ctx->host_rsp = current host rsp.
    a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::R15, OFF_ACTIVE_DEPTH));
    a.add_ri(false, Gp::Rax, 1);
    a.mov_mr(false, Mem::base_disp(Gp::R15, OFF_ACTIVE_DEPTH), Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_RSP), Gp::Rsp);

    // Marshal arg BEFORE switching rsp!
    let lbl_guard_oob = a.new_label();
    let lbl_after_call = a.new_label();
    if layout.use_guard_pages {
        a.lea_rip_label(Gp::Rax, lbl_guard_oob);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP), Gp::Rbx);
    }
    a.mov_rr(false, Gp::Rdi, Gp::Rsi);
    a.mov_rr(true, Gp::Rsp, Gp::Rbx);
    a.ldmxcsr_rip(RelocTarget::Rodata(ro.mxcsr_wasm));
    a.call_reloc(RelocTarget::Func(target_fn));

    // Restore ctx->host_rsp, host rsp, active_depth -= 1, pinned global, host MXCSR (preserve Rax & R11d!).
    a.bind(lbl_after_call);
    if layout.use_guard_pages {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
    }
    if let Some(ref gc) = layout.gc {
        let gc_off = gc.gc_state_off;
        a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 16));
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_STACK_CHAIN),
            Gp::Rcx,
        );
        a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 24));
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_WALK_STOP_RSP),
            Gp::Rcx,
        );
    }
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 0));
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_RSP), Gp::Rcx);
    a.mov_rm(true, Gp::Rsp, Mem::base_disp(Gp::Rsp, 8));
    a.mov_rm(false, Gp::Rcx, Mem::base_disp(Gp::R15, OFF_ACTIVE_DEPTH));
    a.sub_ri(false, Gp::Rcx, 1);
    a.mov_mr(false, Mem::base_disp(Gp::R15, OFF_ACTIVE_DEPTH), Gp::Rcx);
    emit_pinned_store(&mut a, module, layout);
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));

    a.test_rr(false, Gp::R11, Gp::R11);
    a.jcc(Cond::Ne, lbl_trapped);

    a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rsp, 8));
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ret_ok);
    a.mov_mr(false, Mem::base(Gp::Rdx), Gp::Rax); // 32-bit *res_out = eax
    a.bind(lbl_ret_ok);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.jmp(lbl_ret_pop);

    if layout.use_guard_pages {
        a.bind(lbl_guard_oob);
        if isa.has_avx2 || isa.has_avx512 {
            a.vzeroupper();
        }
        a.jmp(lbl_after_call);
    }
    a.bind(lbl_trapped);
    a.mov_ri32(Gp::Rax, u32::from(TRAP_UNREACHABLE));
    a.cmp_ri(false, Gp::R11, i32::from(INTERNAL_EXN_SIGNAL));
    a.cmovcc(Cond::E, false, Gp::R11, Gp::Rax);
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 16));
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_trap_rc);
    a.mov_mr8(Mem::base(Gp::Rcx), Gp::R11);
    a.bind(lbl_trap_rc);
    a.mov_ri32(Gp::Rax, 1);
    a.mov_ri32(Gp::Rcx, 2);
    a.cmp_ri(false, Gp::R11, i32::from(TRAP_HOST));
    a.cmovcc(Cond::E, false, Gp::Rax, Gp::Rcx);

    a.bind(lbl_ret_pop);
    a.add_ri(true, Gp::Rsp, 40);
    a.pop(Gp::R15);
    a.pop(Gp::R14);
    a.pop(Gp::R13);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.ret();

    // Pre-push error stubs.
    a.bind(lbl_fail_host);
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_fail_host_rc);
    a.mov_mi8(Mem::base(Gp::Rcx), TRAP_HOST);
    a.bind(lbl_fail_host_rc);
    a.mov_ri32(Gp::Rax, 2);
    a.ret();

    a.bind(lbl_fail_stack);
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_fail_stack_rc);
    a.mov_mi8(Mem::base(Gp::Rcx), TRAP_CALL_STACK);
    a.bind(lbl_fail_stack_rc);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_active_get_global() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(40);
    let lbl_missing = a.new_label();
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_missing);
    a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::Rdi, 0)); // ac->ctx
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_missing);
    a.jmp_reloc(RelocTarget::Helper(HELPER_READ_GLOBAL));
    a.bind(lbl_missing);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}
