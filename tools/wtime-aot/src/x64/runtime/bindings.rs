//! Zero-copy RO/RW host memory view bindings and thread-safe pure table-0
//! parallel worker dispatch (`wtime_aot_call_pure_worker`).

use wtime_types::ValType;

use super::super::asm::{Asm, Cond, Gp, Label, Mem, RelocTarget};
use super::super::lower::TargetIsa;
use super::super::module::X64Module;
use super::super::{
    CtxLayout, INTERNAL_EXN_SIGNAL, OFF_GUARD_RESUME_PC, OFF_GUARD_RESUME_SP, OFF_HOST_FN,
    OFF_HOST_USER_CTX, OFF_IN_CALL, OFF_MEM_BASE, OFF_MEM_LEN, OFF_MEM_MAX_PAGES,
    OFF_MEM_RESERVE_BYTES, OFF_STACK_FLOOR, RodataConsts, TRAP_HOST, TRAP_INDIRECT_CALL,
    TRAP_TABLE_OOB, TRAP_UNREACHABLE,
};
use super::emit_pinned_load;

// Host descriptors cannot grow. Their unused max-pages word records an explicit RW
// binding, including (NULL, 0). The reservation word stays zero for teardown.
const HOST_RW_BOUND: i32 = 16;

pub(super) fn branch_if_rw_bound(
    a: &mut Asm,
    module: &X64Module,
    layout: &CtxLayout,
    ctx: Gp,
    fail: Label,
) {
    for (i, m) in module.extra_memories.iter().enumerate() {
        if m.host_rw {
            a.cmp_mi(
                false,
                Mem::base_disp(ctx, layout.extra_mem_offs[i] + HOST_RW_BOUND),
                0,
            );
            a.jcc(Cond::Ne, fail);
        }
    }
}

// Candidate [rdx, r8) is nonempty and cannot wrap. Stored intervals are native
// reservations or bindings that previously passed the same non-wrapping check.
fn reject_overlapping_span(a: &mut Asm, base: i32, len: i32, fail: Label) {
    let next = a.new_label();
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rdi, len));
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, next);
    a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::Rdi, base));
    a.cmp_rr(true, Gp::R8, Gp::R10);
    a.jcc(Cond::Be, next);
    a.add_rr(true, Gp::Rax, Gp::R10);
    a.cmp_rr(true, Gp::Rdx, Gp::Rax);
    a.jcc(Cond::B, fail);
    a.bind(next);
}

pub(super) fn emit_export_host_binding(
    module: &X64Module,
    layout: &CtxLayout,
    rw: bool,
    bind: bool,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(160);
    let matches_role =
        |m: &super::super::module::ExtraMemMeta| if rw { m.host_rw } else { m.host_ro };
    if !module.extra_memories.iter().any(matches_role) {
        a.mov_ri32(Gp::Rax, 1);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    }
    let fail = a.new_label();
    let selected = a.new_label();
    let publish = a.new_label();
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, fail);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, fail);
    for (i, m) in module.extra_memories.iter().enumerate() {
        if !matches_role(m) {
            continue;
        }
        let next = a.new_label();
        a.cmp_ri(false, Gp::Rsi, (i + 1) as i32);
        a.jcc(Cond::Ne, next);
        a.lea(
            true,
            Gp::R9,
            Mem::base_disp(Gp::Rdi, layout.extra_mem_offs[i]),
        );
        if bind {
            a.mov_ri64(Gp::R8, m.host_binding_limit());
        }
        a.jmp(selected);
        a.bind(next);
    }
    a.bind(fail);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.bind(selected);
    if bind {
        a.cmp_rr(true, Gp::Rcx, Gp::R8);
        a.jcc(Cond::A, fail);
        a.test_rr(true, Gp::Rcx, Gp::Rcx);
        a.jcc(Cond::E, publish);
        a.test_rr(true, Gp::Rdx, Gp::Rdx);
        a.jcc(Cond::E, fail);
        a.mov_rr(true, Gp::R8, Gp::Rdx);
        a.add_rr(true, Gp::R8, Gp::Rcx);
        a.jcc(Cond::B, fail);
        reject_overlapping_span(&mut a, OFF_MEM_BASE, OFF_MEM_RESERVE_BYTES, fail);
        for (i, m) in module.extra_memories.iter().enumerate() {
            if m.host_ro && !rw {
                continue;
            }
            let next = a.new_label();
            let off = layout.extra_mem_offs[i];
            if rw && m.host_rw {
                a.cmp_ri(false, Gp::Rsi, (i + 1) as i32);
                a.jcc(Cond::E, next);
            }
            let len = if m.host_rw || m.host_ro {
                off + 8
            } else {
                off + 24
            };
            reject_overlapping_span(&mut a, off, len, fail);
            a.bind(next);
        }
    } else {
        a.xor_rr(false, Gp::Rdx, Gp::Rdx);
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
    }
    a.bind(publish);
    a.mov_mr(true, Mem::base(Gp::R9), Gp::Rdx);
    a.mov_mr(true, Mem::base_disp(Gp::R9, 8), Gp::Rcx);
    if rw {
        a.mov_mi8(Mem::base_disp(Gp::R9, HOST_RW_BOUND), u8::from(bind));
    }
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Collects static immutable `table 0` entries eligible for `wtime_aot_call_pure_worker`:
/// defined (non-imported) functions with signature `(i32×4) -> i32` (`is64 = false`)
/// or `(i64×4) -> i64` (`is64 = true`). Returns `(table0_len, Vec<(slot, func_idx, is64)>)`.
pub(crate) fn collect_pure_worker_targets(module: &X64Module) -> (u32, Vec<(u32, u32, bool)>) {
    if module.dyn_tables.contains_key(&0)
        || module.table_is64.first().copied().unwrap_or(false)
        || module.uses_gc
    {
        return (0, Vec::new());
    }
    let Some(&tlen) = module.table_lens.first() else {
        return (0, Vec::new());
    };
    if tlen == 0 || tlen > 65_536 {
        return (tlen, Vec::new());
    }
    let mut slots: Vec<Option<u32>> = vec![None; tlen as usize];
    for seg in &module.elem_segs {
        if let Some((0, base_off)) = seg.active_target {
            let Ok(off) = usize::try_from(base_off) else {
                continue;
            };
            if off
                .checked_add(seg.entries.len())
                .is_none_or(|e| e > slots.len())
            {
                continue;
            }
            for (k, &enc) in seg.entries.iter().enumerate() {
                slots[off + k] = if enc == 0 { None } else { Some(enc - 1) };
            }
        }
    }
    let n_imports = module.imports.len() as u32;
    let mut out = Vec::new();
    for (slot, entry) in slots.into_iter().enumerate() {
        let Some(fidx) = entry else {
            continue;
        };
        if fidx < n_imports {
            continue;
        }
        let Some(ft) = module.func_type(fidx as usize) else {
            continue;
        };
        if ft.params.as_slice() == [ValType::I32; 4] && ft.results.as_slice() == [ValType::I32] {
            out.push((slot as u32, fidx, false));
        } else if ft.params.as_slice() == [ValType::I64; 4]
            && ft.results.as_slice() == [ValType::I64]
        {
            out.push((slot as u32, fidx, true));
        }
    }
    (tlen, out)
}

/// `int32_t wtime_aot_call_pure_worker(const ActiveCall *ac, uint32_t table_slot, const uint64_t *args4, uint64_t *res_out, uint8_t *trap_out)`
///
/// Thread-safe pure worker dispatch for scoped multi-core host fan-out during a host callback:
/// copies `ac->ctx` onto the calling worker thread's own stack (clamping `stack_floor`,
/// disabling `host_fn` and `memory.grow`), installs thread-local guard-page recovery if enabled,
/// and invokes the static `table 0` worker with `[args4[0..4]]`.
pub(super) fn emit_export_call_pure_worker(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
) -> Result<Asm, String> {
    let (tlen, workers) = collect_pure_worker_targets(module);
    let mut a = Asm::with_capacity(256 + workers.len() * 24);
    let lbl_fail_host = a.new_label();
    let lbl_fail_host_rc = a.new_label();

    // SysV args: (ac: Rdi, table_slot: Esi, args4: Rdx, res_out: Rcx, trap_out: R8)
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_fail_host);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_fail_host);
    a.mov_rm(true, Gp::R9, Mem::base_disp(Gp::Rdi, 0)); // ac->ctx
    a.test_rr(true, Gp::R9, Gp::R9);
    a.jcc(Cond::E, lbl_fail_host);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::R9, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::E, lbl_fail_host);

    branch_if_rw_bound(&mut a, module, layout, Gp::R9, lbl_fail_host);
    let ctx_sz = (layout.total_bytes + 15) & !15;
    if workers.is_empty() || ctx_sz > 65_536 {
        if ctx_sz > 65_536 {
            a.jmp(lbl_fail_host);
        } else {
            let lbl_trap_oob = a.new_label();
            let lbl_write_trap = a.new_label();
            let lbl_ret1 = a.new_label();
            a.mov_ri32(Gp::Rax, u32::from(TRAP_INDIRECT_CALL));
            if tlen > 0 {
                a.cmp_ri(false, Gp::Rsi, tlen as i32);
                a.jcc(Cond::B, lbl_write_trap);
            }
            a.bind(lbl_trap_oob);
            a.mov_ri32(Gp::Rax, u32::from(TRAP_TABLE_OOB));
            a.bind(lbl_write_trap);
            a.test_rr(true, Gp::R8, Gp::R8);
            a.jcc(Cond::E, lbl_ret1);
            a.mov_mr8(Mem::base(Gp::R8), Gp::Rax);
            a.bind(lbl_ret1);
            a.mov_ri32(Gp::Rax, 1);
            a.ret();
        }
        a.bind(lbl_fail_host);
        a.test_rr(true, Gp::R8, Gp::R8);
        a.jcc(Cond::E, lbl_fail_host_rc);
        a.mov_mi8(Mem::base(Gp::R8), TRAP_HOST);
        a.bind(lbl_fail_host_rc);
        a.mov_ri32(Gp::Rax, 2);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    }

    let lbl_after_call = a.new_label();
    let lbl_guard_oob = a.new_label();
    let lbl_trapped = a.new_label();
    let lbl_trap_rc = a.new_label();
    let lbl_ret_ok = a.new_label();
    let lbl_ret_pop = a.new_label();

    // Push 6 callee-saved regs (48 B) + sub rsp, 56 + ctx_sz => rsp % 16 == 0 and (rsp + 48) % 16 == 0:
    //   [rsp + 0]       = host_mxcsr
    //   [rsp + 8]       = res_out (rcx)
    //   [rsp + 16]      = trap_out (r8)
    //   [rsp + 24]      = args4 (rdx)
    //   [rsp + 32]      = table_slot (esi)
    //   [rsp + 48..]    = thread-local Ctx copy (`ctx_sz` bytes, 16-byte aligned)
    let frame_bytes = (56 + ctx_sz) as i32;
    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);
    a.push(Gp::R13);
    a.push(Gp::R14);
    a.push(Gp::R15);
    a.sub_ri(true, Gp::Rsp, frame_bytes);

    a.stmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::Rcx);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::R8);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 24), Gp::Rdx);
    a.mov_mr(false, Mem::base_disp(Gp::Rsp, 32), Gp::Rsi);

    // Copy `parent_ctx` (R9) -> `worker_ctx` (R15 = Rsp + 48), 8 bytes per step.
    a.lea(true, Gp::R15, Mem::base_disp(Gp::Rsp, 48));
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    let lbl_copy = a.new_label();
    a.bind(lbl_copy);
    a.mov_rm(true, Gp::Rbx, Mem::indexed(Gp::R9, Gp::Rax, 1, 0));
    a.mov_mr(true, Mem::indexed(Gp::R15, Gp::Rax, 1, 0), Gp::Rbx);
    a.add_ri(true, Gp::Rax, 8);
    a.cmp_ri(true, Gp::Rax, ctx_sz as i32);
    a.jcc(Cond::B, lbl_copy);

    // Load shared mem_base from ac->mem ([Rdi + 8]) and shared mem_len from worker_ctx.
    a.mov_rm(true, Gp::R14, Mem::base_disp(Gp::Rdi, 8));
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_BASE), Gp::R14);
    a.mov_rm(true, Gp::R13, Mem::base_disp(Gp::R15, OFF_MEM_LEN));

    // Isolate worker_ctx: disable host_fn, freeze mem.max_pages = mem_len >> page_size_log2, set thread-local stack_floor.
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_USER_CTX), Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_FN), Gp::Rax);
    a.mov_rr(true, Gp::Rax, Gp::R13);
    if module.memory_page_size_log2 != 0 {
        a.shr_imm(true, Gp::Rax, module.memory_page_size_log2);
    }
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_MAX_PAGES), Gp::Rax);
    a.mov_rr(true, Gp::Rax, Gp::Rsp);
    a.mov_ri64(Gp::Rbx, 512 << 10);
    a.xor_rr(false, Gp::Rbp, Gp::Rbp);
    a.sub_rr(true, Gp::Rax, Gp::Rbx);
    a.cmovcc(Cond::B, true, Gp::Rax, Gp::Rbp);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_STACK_FLOOR), Gp::Rax);

    if layout.use_guard_pages {
        a.lea_rip_label(Gp::Rax, lbl_guard_oob);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP), Gp::Rsp);
    }
    emit_pinned_load(&mut a, module, layout);
    a.ldmxcsr_rip(RelocTarget::Rodata(ro.mxcsr_wasm));

    // Load 4 scalar arguments from args4 and dispatch static table 0 slot.
    a.mov_rm(true, Gp::Rbx, Mem::base_disp(Gp::Rsp, 24));
    a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::Rbx, 0));
    a.mov_rm(true, Gp::Rsi, Mem::base_disp(Gp::Rbx, 8));
    a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rbx, 16));
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rbx, 24));
    a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::Rsp, 32));

    for &(slot, fidx, is64) in &workers {
        let lbl_next = a.new_label();
        a.cmp_ri(false, Gp::Rax, slot as i32);
        a.jcc(Cond::Ne, lbl_next);
        if !is64 {
            a.mov_rr(false, Gp::Rdi, Gp::Rdi);
            a.mov_rr(false, Gp::Rsi, Gp::Rsi);
            a.mov_rr(false, Gp::Rdx, Gp::Rdx);
            a.mov_rr(false, Gp::Rcx, Gp::Rcx);
        }
        a.call_reloc(RelocTarget::Func(fidx));
        if !is64 {
            a.mov_rr(false, Gp::Rax, Gp::Rax);
        }
        a.jmp(lbl_after_call);
        a.bind(lbl_next);
    }

    // No matching worker slot: TRAP_TABLE_OOB if slot >= tlen, else TRAP_INDIRECT_CALL.
    a.mov_ri32(Gp::R11, u32::from(TRAP_INDIRECT_CALL));
    a.mov_ri32(Gp::Rbx, u32::from(TRAP_TABLE_OOB));
    a.cmp_ri(false, Gp::Rax, tlen as i32);
    a.cmovcc(Cond::Ae, false, Gp::R11, Gp::Rbx);
    if layout.use_guard_pages {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
    }
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.jmp(lbl_trapped);

    a.bind(lbl_after_call);
    if layout.use_guard_pages {
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rcx);
    }
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.test_rr(false, Gp::R11, Gp::R11);
    a.jcc(Cond::Ne, lbl_trapped);

    a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rsp, 8));
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ret_ok);
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::Rax);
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
    a.add_ri(true, Gp::Rsp, frame_bytes);
    a.pop(Gp::R15);
    a.pop(Gp::R14);
    a.pop(Gp::R13);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.ret();

    a.bind(lbl_fail_host);
    a.test_rr(true, Gp::R8, Gp::R8);
    a.jcc(Cond::E, lbl_fail_host_rc);
    a.mov_mi8(Mem::base(Gp::R8), TRAP_HOST);
    a.bind(lbl_fail_host_rc);
    a.mov_ri32(Gp::Rax, 2);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}
