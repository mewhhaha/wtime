//! wtime-aot Guest ABI 8 metadata exports, instance construction (`wtime_aot_new`),
//! teardown/scrubbing (`wtime_aot_drop`), and `--pgo-gen` profile flushing.

use super::super::asm::{Asm, Cond, Gp, Mem, RelocTarget};
use super::super::lower::TargetIsa;
use super::super::module::X64Module;
use super::super::{
    CtxLayout, EXN_SLAB_BYTES, GUARD_RESERVE_BYTES, GUEST_STACK_FLOOR_HEADROOM,
    GUEST_STACK_GUARD_BYTES, GUEST_STACK_SCRUB_HEADROOM, GUEST_STACK_TOTAL_BYTES,
    GUEST_STACK_USABLE_BYTES, HELPER_INITIALIZE, INTERNAL_EXN_SIGNAL, OFF_CPU_HAS_CET_SS,
    OFF_GUARD_RESUME_PC, OFF_GUARD_RESUME_SP, OFF_GUEST_STACK_BASE, OFF_GUEST_STACK_LOW_WATER,
    OFF_GUEST_STACK_TOP, OFF_HANDLE_ALLOC_BYTES, OFF_HOST_FN, OFF_HOST_RSP, OFF_HOST_USER_CTX,
    OFF_IN_CALL, OFF_MEM_BASE, OFF_MEM_LEN, OFF_MEM_MAX_PAGES, OFF_MEM_RESERVE_BYTES,
    OFF_STACK_FLOOR, RodataConsts, TRAP_ALLOC_FAILED, TRAP_MEM_LIMIT, TRAP_MEM_TOO_LARGE, TRAP_OOB,
    TRAP_UNREACHABLE, TRAP_UNSUPPORTED_ISA, gc_rt,
};
use super::{
    AT_FDCWD_I32, CpuidSource, MADV_NOHUGEPAGE, MAP_PRIVATE_ANON, MAP_PRIVATE_ANON_NORESERVE,
    MprotectSiteMarker, O_WRONLY_CREAT_TRUNC, PROT_NONE, PROT_RW, RuntimeTables, RuntimeTestHooks,
    SA_FLAGS_CDYLIB, SIGSEGV, SYS_CLOSE, SYS_GETPID, SYS_GETTID, SYS_MADVISE, SYS_MMAP,
    SYS_MPROTECT, SYS_MUNMAP, SYS_OPENAT, SYS_RT_SIGACTION, SYS_RT_SIGRETURN, SYS_TGKILL,
    SYS_WRITE, TRAP_MESSAGES, emit_mprotect_syscall, emit_pinned_store, emit_rdsspq,
};

// ---- The 18 Library Protocol v1 (wtime-aot Guest ABI 8) C ABI Exports ----

pub(super) fn emit_export_abi_version() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(16);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_trap_message(tables: &RuntimeTables) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(96);
    let lbl_invalid = a.new_label();
    let lbl_skip_ptr = a.new_label();
    let lbl_skip_len = a.new_label();

    // Zero-extend `dil` defensively (caller may pass dirty upper bits in `edi`).
    a.movzx_rr8(Gp::Rax, Gp::Rdi);
    a.sub_ri(false, Gp::Rax, 1);
    a.cmp_ri(false, Gp::Rax, TRAP_MESSAGES.len() as i32);
    a.jcc(Cond::Ae, lbl_invalid);

    a.lea_rip(Gp::R8, RelocTarget::Rodata(tables.trap_table_off));
    a.movsxd_rm(Gp::R10, Mem::indexed(Gp::R8, Gp::Rax, 8, 0));
    a.add_rr(true, Gp::R10, Gp::R8);
    a.mov_rm(false, Gp::Rcx, Mem::indexed(Gp::R8, Gp::Rax, 8, 4));

    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_skip_ptr);
    a.mov_mr(true, Mem::base(Gp::Rsi), Gp::R10);
    a.bind(lbl_skip_ptr);

    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_skip_len);
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::Rcx);
    a.bind(lbl_skip_len);

    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.ret();

    a.bind(lbl_invalid);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_import_count(tables: &RuntimeTables) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(16);
    a.mov_ri32(Gp::Rax, tables.imp_count);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_import_name(tables: &RuntimeTables) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(128);
    if tables.imp_count == 0 {
        a.mov_ri32(Gp::Rax, 1);
        a.ret();
        a.finish_labels()?;
        return Ok(a);
    }
    let lbl_invalid = a.new_label();
    let lbl_s1 = a.new_label();
    let lbl_s2 = a.new_label();
    let lbl_s3 = a.new_label();
    let lbl_s4 = a.new_label();

    a.mov_rr(false, Gp::Rax, Gp::Rdi); // zero-extend u32 idx
    a.cmp_ri(false, Gp::Rax, tables.imp_count as i32);
    a.jcc(Cond::Ae, lbl_invalid);

    a.lea_rip(Gp::R9, RelocTarget::Rodata(tables.imp_table_off));
    a.shl_imm(true, Gp::Rax, 4); // idx * 16
    a.add_rr(true, Gp::Rax, Gp::R9);

    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_s1);
    a.movsxd_rm(Gp::R10, Mem::base_disp(Gp::Rax, 0));
    a.add_rr(true, Gp::R10, Gp::R9);
    a.mov_mr(true, Mem::base(Gp::Rsi), Gp::R10);
    a.bind(lbl_s1);

    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_s2);
    a.mov_rm(false, Gp::R10, Mem::base_disp(Gp::Rax, 4));
    a.mov_mr(true, Mem::base(Gp::Rdx), Gp::R10);
    a.bind(lbl_s2);

    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_s3);
    a.movsxd_rm(Gp::R10, Mem::base_disp(Gp::Rax, 8));
    a.add_rr(true, Gp::R10, Gp::R9);
    a.mov_mr(true, Mem::base(Gp::Rcx), Gp::R10);
    a.bind(lbl_s3);

    a.test_rr(true, Gp::R8, Gp::R8);
    a.jcc(Cond::E, lbl_s4);
    a.mov_rm(false, Gp::R10, Mem::base_disp(Gp::Rax, 12));
    a.mov_mr(true, Mem::base(Gp::R8), Gp::R10);
    a.bind(lbl_s4);

    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.ret();

    a.bind(lbl_invalid);
    a.mov_ri32(Gp::Rax, 1);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

pub(super) fn emit_export_new(
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
    hooks: RuntimeTestHooks,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(512);
    let lbl_fail_isa = a.new_label();
    let lbl_fail_mem_limit = a.new_label();
    let lbl_fail_mem_too_large = a.new_label();
    let lbl_fail_alloc_none = a.new_label();
    let lbl_fail_alloc_cleanup = a.new_label();
    let lbl_fail_init_cleanup = a.new_label();
    let lbl_cleanup_ctx = a.new_label();
    let lbl_fail_no_ctx = a.new_label();
    let lbl_ret_null = a.new_label();
    let lbl_cet_done = a.new_label();

    // SysV entry: rsp % 16 == 8. Push 6 callee-saved regs (48 B) + sub rsp, frame_bytes => rsp % 16 == 0.
    // Strictly disjoint stack slots:
    //   [rsp + 0]      = host_mxcsr
    //   [rsp + 8]      = user_ctx
    //   [rsp + 16]     = host_fn
    //   [rsp + 24]     = mem_limit_pages
    //   [rsp + 32]     = trap_out
    //   [rsp + 40]     = saved_trap_byte
    //   [rsp + 48]     = cpu_has_cet_ss
    //   [rsp + 56..88] = struct kernel_sigaction (when `layout.use_guard_pages`)
    let frame_bytes: i32 = if layout.use_guard_pages { 88 } else { 56 };
    let lbl_guard_oob = a.new_label();
    let lbl_sig_handler = a.new_label();
    let lbl_sig_restorer = a.new_label();
    a.push(Gp::Rbx);
    a.push(Gp::Rbp);
    a.push(Gp::R12);
    a.push(Gp::R13);
    a.push(Gp::R14);
    a.push(Gp::R15);
    a.sub_ri(true, Gp::Rsp, frame_bytes);

    a.stmxcsr(Mem::base_disp(Gp::Rsp, 0));
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::Rdi);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::Rsi);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 24), Gp::Rdx);
    a.mov_mr(true, Mem::base_disp(Gp::Rsp, 32), Gp::Rcx);
    a.mov_mi32(false, Mem::base_disp(Gp::Rsp, 48), 0);

    // ---- Step A: Mandatory CPUID & zero-syscall CET SHSTK gate ----
    // 1. Leaf 0 -> preserve max_leaf in ebp (survives leaves 1, 0x8000_0000, 0x8000_0001).
    match hooks.cpuid {
        CpuidSource::Real => {
            a.xor_rr(false, Gp::Rax, Gp::Rax);
            a.cpuid();
        }
        #[cfg(test)]
        CpuidSource::Mock { max_leaf, .. } => {
            a.mov_ri32(Gp::Rax, max_leaf);
        }
    }
    a.mov_rr(false, Gp::Rbp, Gp::Rax);
    a.cmp_ri(false, Gp::Rbp, 1);
    a.jcc(Cond::B, lbl_fail_isa);
    if isa.has_abm_bmi1 || isa.has_bmi2 || isa.has_avx2 || isa.has_avx512 {
        a.cmp_ri(false, Gp::Rbp, 7);
        a.jcc(Cond::B, lbl_fail_isa);
    }

    // 2. Leaf 1 -> require x86-64-v2 baseline: SSSE3 (bit 9), SSE4.1 (bit 19), SSE4.2 (bit 20), POPCNT (bit 23),
    //    plus OSXSAVE (bit 27) & AVX (bit 28) when AVX2/AVX-512 codegen is enabled.
    match hooks.cpuid {
        CpuidSource::Real => {
            a.mov_ri32(Gp::Rax, 1);
            a.cpuid();
        }
        #[cfg(test)]
        CpuidSource::Mock { ecx1, .. } => {
            a.mov_ri32(Gp::Rcx, ecx1);
        }
    }
    let mut baseline_mask: i32 = (1 << 9) | (1 << 19) | (1 << 20) | (1 << 23);
    if isa.has_avx2 || isa.has_avx512 {
        baseline_mask |= (1 << 27) | (1 << 28); // OSXSAVE + AVX
    }
    a.and_ri(false, Gp::Rcx, baseline_mask);
    a.cmp_ri(false, Gp::Rcx, baseline_mask);
    a.jcc(Cond::Ne, lbl_fail_isa);

    // 2b. Verify OS enabled XMM/YMM (+ opmask/ZMM for AVX-512) state saving via XGETBV(0)!
    if isa.has_avx2 || isa.has_avx512 {
        match hooks.cpuid {
            CpuidSource::Real => {
                a.xor_rr(false, Gp::Rcx, Gp::Rcx);
                a.xgetbv();
            }
            #[cfg(test)]
            CpuidSource::Mock { xcr0, .. } => {
                a.mov_ri32(Gp::Rax, xcr0);
            }
        }
        let xcr0_mask: i32 = if isa.has_avx512 { 0xe6 } else { 0x6 };
        a.and_ri(false, Gp::Rax, xcr0_mask);
        a.cmp_ri(false, Gp::Rax, xcr0_mask);
        a.jcc(Cond::Ne, lbl_fail_isa);
    }

    // 3. Optional ABM (LZCNT) + BMI1 (TZCNT) + BMI2 (SHLX/SHRX/SARX/RORX) + AVX2 when compiled for x64-v3.
    if isa.has_abm_bmi1 {
        match hooks.cpuid {
            CpuidSource::Real => {
                a.mov_ri32(Gp::Rax, 0x8000_0000);
                a.cpuid();
            }
            #[cfg(test)]
            CpuidSource::Mock { ext_max, .. } => {
                a.mov_ri32(Gp::Rax, ext_max);
            }
        }
        // Unsigned comparison! Never signed `jl` because bit 31 is set.
        a.cmp_ri(false, Gp::Rax, 0x8000_0001u32 as i32);
        a.jcc(Cond::B, lbl_fail_isa);

        match hooks.cpuid {
            CpuidSource::Real => {
                a.mov_ri32(Gp::Rax, 0x8000_0001);
                a.cpuid();
            }
            #[cfg(test)]
            CpuidSource::Mock { ext_ecx, .. } => {
                a.mov_ri32(Gp::Rcx, ext_ecx);
            }
        }
        a.and_ri(false, Gp::Rcx, 1 << 5);
        a.jcc(Cond::E, lbl_fail_isa);
    }
    let mut need_ebx7: u32 = 0;
    if isa.has_abm_bmi1 {
        need_ebx7 |= 1 << 3; // BMI1
    }
    if isa.has_avx2 || isa.has_avx512 {
        need_ebx7 |= 1 << 5; // AVX2
    }
    if isa.has_bmi2 {
        need_ebx7 |= 1 << 8; // BMI2
    }
    if isa.has_avx512 {
        need_ebx7 |= (1 << 16) | (1 << 17) | (1 << 30) | (1u32 << 31); // AVX512F+DQ+BW+VL
    }
    if need_ebx7 != 0 {
        match hooks.cpuid {
            CpuidSource::Real => {
                a.mov_ri32(Gp::Rax, 7);
                a.xor_rr(false, Gp::Rcx, Gp::Rcx);
                a.cpuid();
            }
            #[cfg(test)]
            CpuidSource::Mock { ebx7, .. } => {
                a.mov_ri32(Gp::Rbx, ebx7);
            }
        }
        a.and_ri(false, Gp::Rbx, need_ebx7 as i32);
        a.cmp_ri(false, Gp::Rbx, need_ebx7 as i32);
        a.jcc(Cond::Ne, lbl_fail_isa);
    }

    // 4. Zero-syscall calling-thread CET SHSTK check (using preserved max_leaf in ebp even on x64-v2!).
    a.cmp_ri(false, Gp::Rbp, 7);
    a.jcc(Cond::B, lbl_cet_done);
    match hooks.cpuid {
        CpuidSource::Real => {
            a.mov_ri32(Gp::Rax, 7);
            a.xor_rr(false, Gp::Rcx, Gp::Rcx);
            a.cpuid();
        }
        #[cfg(test)]
        CpuidSource::Mock { ecx7, .. } => {
            a.mov_ri32(Gp::Rcx, ecx7);
        }
    }
    a.and_ri(false, Gp::Rcx, 1 << 7); // CET_SS
    a.jcc(Cond::E, lbl_cet_done);
    a.mov_mi8(Mem::base_disp(Gp::Rsp, 48), 1);
    emit_rdsspq(&mut a, Gp::Rax, hooks.rdssp);
    a.test_rr(true, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_fail_isa);
    a.bind(lbl_cet_done);

    // ---- Step B: Memory limit validation BEFORE any mmap ----
    let ps0 = module.memory_page_size_log2;
    let mem0_hard_cap = if ps0 == 0 {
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
    if let Some((mem_min, declared_max)) = module.memory {
        let lbl_have_lim = a.new_label();
        let default_lim = if ps0 == 0 {
            if module.memory64 {
                mem_min.max(8u64 << 30)
            } else {
                u32::MAX as u64
            }
        } else if module.memory64 {
            mem_min.max(131_072) // 8 GiB default reservation ceiling for memory64
        } else {
            65_536
        };
        let hard_cap = mem0_hard_cap;
        a.mov_rm(true, Gp::Rbx, Mem::base_disp(Gp::Rsp, 24)); // mem_limit_pages
        a.test_rr(true, Gp::Rbx, Gp::Rbx);
        a.jcc(Cond::Ne, lbl_have_lim);
        a.mov_ri64(Gp::Rbx, default_lim);
        a.bind(lbl_have_lim);

        a.mov_ri64(Gp::Rax, mem_min);
        a.cmp_rr(true, Gp::Rax, Gp::Rbx);
        a.jcc(Cond::A, lbl_fail_mem_limit);

        let clamped_decl = declared_max.min(hard_cap);
        a.mov_ri64(Gp::Rbp, clamped_decl);
        a.cmp_rr(true, Gp::Rbx, Gp::Rbp);
        a.cmovcc(Cond::B, true, Gp::Rbp, Gp::Rbx); // rbp = max_p = min(declared_max, limit, hard_cap)

        a.cmp_rr(true, Gp::Rax, Gp::Rbp);
        a.jcc(Cond::A, lbl_fail_mem_too_large);
    } else {
        a.xor_rr(false, Gp::Rbp, Gp::Rbp);
    }
    for em in &module.extra_memories {
        let hard_cap = if em.page_size_log2 == 0 {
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
            a.jmp(lbl_fail_mem_too_large);
        }
    }

    // ---- Step C1: mmap Ctx ----
    a.xor_rr(false, Gp::Rdi, Gp::Rdi);
    a.mov_ri64(Gp::Rsi, layout.total_bytes as u64);
    a.mov_ri32(Gp::Rdx, PROT_RW);
    a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON);
    a.mov_ri64(Gp::R8, u64::MAX);
    a.xor_rr(false, Gp::R9, Gp::R9);
    a.mov_ri32(Gp::Rax, SYS_MMAP);
    a.syscall();
    a.cmp_ri(true, Gp::Rax, -4095);
    a.jcc(Cond::Ae, lbl_fail_alloc_none);
    a.mov_rr(true, Gp::R15, Gp::Rax);

    a.mov_ri64(Gp::Rax, layout.total_bytes as u64);
    a.mov_mr(
        true,
        Mem::base_disp(Gp::R15, OFF_HANDLE_ALLOC_BYTES),
        Gp::Rax,
    );
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rsp, 8));
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_USER_CTX), Gp::Rax);
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rsp, 16));
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_FN), Gp::Rax);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rsp, 48));
    a.mov_mr8(Mem::base_disp(Gp::R15, OFF_CPU_HAS_CET_SS), Gp::Rax);

    // ---- Step C2: mmap dedicated guest stack (64 KiB PROT_NONE guard + 8 MiB RW) ----
    a.xor_rr(false, Gp::Rdi, Gp::Rdi);
    a.mov_ri64(Gp::Rsi, GUEST_STACK_TOTAL_BYTES as u64);
    a.mov_ri32(Gp::Rdx, PROT_NONE);
    a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON_NORESERVE);
    a.mov_ri64(Gp::R8, u64::MAX);
    a.xor_rr(false, Gp::R9, Gp::R9);
    a.mov_ri32(Gp::Rax, SYS_MMAP);
    a.syscall();
    a.cmp_ri(true, Gp::Rax, -4095);
    a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
    a.mov_rr(true, Gp::Rbx, Gp::Rax);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_BASE), Gp::Rbx);

    // mprotect(stack_base + 64 KiB, 8 MiB, PROT_RW)
    a.lea(
        true,
        Gp::Rdi,
        Mem::base_disp(Gp::Rbx, GUEST_STACK_GUARD_BYTES as i32),
    );
    a.mov_ri64(Gp::Rsi, GUEST_STACK_USABLE_BYTES as u64);
    a.mov_ri32(Gp::Rdx, PROT_RW);
    emit_mprotect_syscall(&mut a, hooks, MprotectSiteMarker::guest_stack());
    a.cmp_ri(true, Gp::Rax, -4095);
    a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);

    // Linux may fault in 2 MiB on the first write to this mostly unused stack.
    // The syscall preserves the usable stack range in RDI and RSI. Treat the
    // advice as best effort for kernels or sandboxes that reject it.
    a.mov_ri32(Gp::Rdx, MADV_NOHUGEPAGE);
    a.mov_ri32(Gp::Rax, SYS_MADVISE);
    a.syscall();

    a.lea(
        true,
        Gp::Rax,
        Mem::base_disp(Gp::Rbx, GUEST_STACK_TOTAL_BYTES as i32),
    );
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP), Gp::Rax);
    if layout.spectre_mitigations {
        a.mov_mr(
            true,
            Mem::base_disp(Gp::R15, OFF_GUEST_STACK_LOW_WATER),
            Gp::Rax,
        );
    }
    a.lea(
        true,
        Gp::Rax,
        Mem::base_disp(
            Gp::Rbx,
            (GUEST_STACK_GUARD_BYTES + GUEST_STACK_FLOOR_HEADROOM) as i32,
        ),
    );
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_STACK_FLOOR), Gp::Rax);

    // ---- Step C3: Linear memory reservation & initial mprotect ----
    a.xor_rr(false, Gp::R14, Gp::R14);
    a.xor_rr(false, Gp::R13, Gp::R13);
    if let Some((mem_min, _)) = module.memory {
        if layout.use_guard_pages {
            // Opt-in `--guard-pages` (`memory32`): ALWAYS reserve `8 GiB + 64 KiB` PROT_NONE
            // (even when `max_pages == 0`) so any guest OOB access faults cleanly inside
            // `[mem_base, mem_base + GUARD_RESERVE_BYTES)`.
            a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_MAX_PAGES), Gp::Rbp);
            a.mov_ri64(Gp::Rbx, GUARD_RESERVE_BYTES);

            a.xor_rr(false, Gp::Rdi, Gp::Rdi);
            a.mov_rr(true, Gp::Rsi, Gp::Rbx);
            a.mov_ri32(Gp::Rdx, PROT_NONE);
            a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON_NORESERVE);
            a.mov_ri64(Gp::R8, u64::MAX);
            a.xor_rr(false, Gp::R9, Gp::R9);
            a.mov_ri32(Gp::Rax, SYS_MMAP);
            a.syscall();
            a.cmp_ri(true, Gp::Rax, -4095);
            a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);

            a.mov_rr(true, Gp::R14, Gp::Rax);
            a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_BASE), Gp::R14);
            a.mov_mr(
                true,
                Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                Gp::Rbx,
            );

            if mem_min > 0 && mem_min <= 65_536 {
                a.mov_ri64(Gp::R13, mem_min << 16);
                a.mov_rr(true, Gp::Rdi, Gp::R14);
                a.mov_rr(true, Gp::Rsi, Gp::R13);
                a.mov_ri32(Gp::Rdx, PROT_RW);
                emit_mprotect_syscall(&mut a, hooks, MprotectSiteMarker::initial_memory());
                a.cmp_ri(true, Gp::Rax, -4095);
                a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
                a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_LEN), Gp::R13);
            }
        } else {
            let lbl_mem_done = a.new_label();
            a.test_rr(true, Gp::Rbp, Gp::Rbp);
            a.jcc(Cond::E, lbl_mem_done);

            a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_MAX_PAGES), Gp::Rbp);
            if ps0 != 0 {
                // 64-bit shift so 65_536 << 16 == 4 GiB never truncates!
                a.mov_rr(true, Gp::Rbx, Gp::Rbp);
                a.shl_imm(true, Gp::Rbx, ps0);
            } else {
                // Align virtual reservation up to OS 4 KiB page granularity.
                a.lea(true, Gp::Rbx, Mem::base_disp(Gp::Rbp, 4095));
                a.and_ri(true, Gp::Rbx, !4095i32);
            }

            a.xor_rr(false, Gp::Rdi, Gp::Rdi);
            a.mov_rr(true, Gp::Rsi, Gp::Rbx);
            a.mov_ri32(Gp::Rdx, PROT_NONE);
            a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON_NORESERVE);
            a.mov_ri64(Gp::R8, u64::MAX);
            a.xor_rr(false, Gp::R9, Gp::R9);
            a.mov_ri32(Gp::Rax, SYS_MMAP);
            a.syscall();
            a.cmp_ri(true, Gp::Rax, -4095);
            a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);

            a.mov_rr(true, Gp::R14, Gp::Rax);
            a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_BASE), Gp::R14);
            a.mov_mr(
                true,
                Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
                Gp::Rbx,
            );

            if mem_min > 0 && mem_min <= mem0_hard_cap {
                let init_guest_bytes = mem_min << ps0;
                let init_commit_bytes = (init_guest_bytes + 4095) & !4095;
                a.mov_ri64(Gp::R13, init_guest_bytes);
                a.mov_rr(true, Gp::Rdi, Gp::R14);
                a.mov_ri64(Gp::Rsi, init_commit_bytes);
                a.mov_ri32(Gp::Rdx, PROT_RW);
                emit_mprotect_syscall(&mut a, hooks, MprotectSiteMarker::initial_memory());
                a.cmp_ri(true, Gp::Rax, -4095);
                a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
                a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_LEN), Gp::R13);
            }
            a.bind(lbl_mem_done);
        }
    }

    // ---- Step C3b: Additional linear memories `1..N` (`multi-memory`) ----
    for (mi, em) in module.extra_memories.iter().enumerate() {
        if em.host_ro || em.host_rw {
            // The caller owns the backing. Leave reserve_bytes zero even while bound.
            continue;
        }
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
            // Already rejected unconditionally in Step B above; skip dead compile-time shift.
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
        a.mov_ri64(Gp::Rax, eff_max);
        a.mov_mr(true, Mem::base_disp(Gp::R15, desc_off + 16), Gp::Rax);
        let reserve_bytes = ((eff_max << eps) + 4095) & !4095;
        a.mov_ri64(Gp::Rbx, reserve_bytes);
        a.xor_rr(false, Gp::Rdi, Gp::Rdi);
        a.mov_rr(true, Gp::Rsi, Gp::Rbx);
        a.mov_ri32(Gp::Rdx, PROT_NONE);
        a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON_NORESERVE);
        a.mov_ri64(Gp::R8, u64::MAX);
        a.xor_rr(false, Gp::R9, Gp::R9);
        a.mov_ri32(Gp::Rax, SYS_MMAP);
        a.syscall();
        a.cmp_ri(true, Gp::Rax, -4095);
        a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
        a.mov_mr(true, Mem::base_disp(Gp::R15, desc_off), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, desc_off + 24), Gp::Rbx);
        if em.min_pages > 0 {
            let init_len = em.min_pages << eps;
            let init_commit = (init_len + 4095) & !4095;
            a.mov_rr(true, Gp::Rdi, Gp::Rax);
            a.mov_ri64(Gp::Rsi, init_commit);
            a.mov_ri32(Gp::Rdx, PROT_RW);
            a.mov_ri32(Gp::Rax, SYS_MPROTECT);
            a.syscall();
            a.cmp_ri(true, Gp::Rax, -4095);
            a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
            a.mov_ri64(Gp::Rax, init_len);
            a.mov_mr(true, Mem::base_disp(Gp::R15, desc_off + 8), Gp::Rax);
        }
    }

    // ---- Step C3c: Exception arena slab (demand-paged RW, allocated ONLY for EH modules) ----
    if let Some(exn_off) = layout.exn_state_off {
        a.xor_rr(false, Gp::Rdi, Gp::Rdi);
        a.mov_ri64(Gp::Rsi, EXN_SLAB_BYTES as u64);
        a.mov_ri32(Gp::Rdx, PROT_RW);
        a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON);
        a.mov_ri64(Gp::R8, u64::MAX);
        a.xor_rr(false, Gp::R9, Gp::R9);
        a.mov_ri32(Gp::Rax, SYS_MMAP);
        a.syscall();
        a.cmp_ri(true, Gp::Rax, -4095);
        a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
        a.mov_mr(true, Mem::base_disp(Gp::R15, exn_off + 8), Gp::Rax);
        a.mov_ri64(Gp::Rax, 16);
        a.mov_mr(true, Mem::base_disp(Gp::R15, exn_off + 16), Gp::Rax);
        a.mov_ri64(Gp::Rax, EXN_SLAB_BYTES as u64);
        a.mov_mr(true, Mem::base_disp(Gp::R15, exn_off + 24), Gp::Rax);
    }

    // ---- Step C3d: Dynamic tables (demand-paged RW mmap, allocated ONLY when `dyn_tables` non-empty) ----
    for &(desc_off, min_len, max_len) in layout.dyn_tables.values() {
        let reserve_bytes = if max_len > 0 {
            ((u64::from(max_len) * 8) + 4095) & !4095
        } else {
            0
        };
        if reserve_bytes > 0 {
            a.xor_rr(false, Gp::Rdi, Gp::Rdi);
            a.mov_ri64(Gp::Rsi, reserve_bytes);
            a.mov_ri32(Gp::Rdx, PROT_RW);
            a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON);
            a.mov_ri64(Gp::R8, u64::MAX);
            a.xor_rr(false, Gp::R9, Gp::R9);
            a.mov_ri32(Gp::Rax, SYS_MMAP);
            a.syscall();
            a.cmp_ri(true, Gp::Rax, -4095);
            a.jcc(Cond::Ae, lbl_fail_alloc_cleanup);
            a.mov_mr(true, Mem::base_disp(Gp::R15, desc_off), Gp::Rax);
            a.mov_ri32(Gp::Rax, min_len);
            a.mov_mr(false, Mem::base_disp(Gp::R15, desc_off + 8), Gp::Rax);
            a.mov_ri32(Gp::Rax, max_len);
            a.mov_mr(false, Mem::base_disp(Gp::R15, desc_off + 12), Gp::Rax);
            a.mov_ri64(Gp::Rax, reserve_bytes);
            a.mov_mr(true, Mem::base_disp(Gp::R15, desc_off + 16), Gp::Rax);
        }
    }

    // ---- Step C3d2: Wasm GC semi-space heap + passive GC elem buffer (GC modules only) ----
    gc_rt::emit_gc_heap_init(&mut a, layout, lbl_fail_alloc_cleanup);

    // ---- Step C3e: Native PGO counter buffer (`--pgo-gen` only) ----
    if let Some(ref pgo) = layout.pgo_gen {
        emit_x64_init_pgo_buffer(&mut a, Gp::R15, pgo, lbl_fail_alloc_cleanup);
    }

    // ---- Step C4: Thread-safe one-time chained SIGSEGV handler install (`--guard-pages` only) ----
    if layout.use_guard_pages {
        let lbl_guard_spin = a.new_label();
        let lbl_guard_try = a.new_label();
        let lbl_guard_done = a.new_label();
        let lbl_guard_fail = a.new_label();
        a.lea_rip(Gp::Rbx, RelocTarget::GuardState);
        a.bind(lbl_guard_spin);
        a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rbx, 0));
        a.cmp_ri(true, Gp::Rax, 2);
        a.jcc(Cond::E, lbl_guard_done);
        a.test_rr(true, Gp::Rax, Gp::Rax);
        a.jcc(Cond::E, lbl_guard_try);
        a.pause();
        a.jmp(lbl_guard_spin);

        a.bind(lbl_guard_try);
        a.mov_ri32(Gp::Rcx, 1);
        a.lock_cmpxchg_mr(true, Mem::base_disp(Gp::Rbx, 0), Gp::Rcx);
        a.jcc(Cond::Ne, lbl_guard_spin);

        // We hold the one-time install lock (`GuardState.install_state == 1`).
        a.lea_rip_label(Gp::Rax, lbl_sig_handler);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 56), Gp::Rax);
        a.mov_ri64(Gp::Rax, SA_FLAGS_CDYLIB);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 64), Gp::Rax);
        a.lea_rip_label(Gp::Rax, lbl_sig_restorer);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 72), Gp::Rax);
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 80), Gp::Rax);
        a.mov_ri32(Gp::Rdi, SIGSEGV);
        a.lea(true, Gp::Rsi, Mem::base_disp(Gp::Rsp, 56));
        a.lea(true, Gp::Rdx, Mem::base_disp(Gp::Rbx, 8)); // oldact -> GuardState.prev_sa
        a.mov_ri32(Gp::R10, 8);
        a.mov_ri32(Gp::Rax, SYS_RT_SIGACTION);
        a.syscall();
        a.cmp_ri(true, Gp::Rax, -4095);
        a.jcc(Cond::Ae, lbl_guard_fail);
        a.mov_ri32(Gp::Rax, 2);
        a.mov_mr(true, Mem::base_disp(Gp::Rbx, 0), Gp::Rax);
        a.jmp(lbl_guard_done);

        a.bind(lbl_guard_fail);
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::Rbx, 0), Gp::Rax);
        a.jmp(lbl_fail_alloc_cleanup);

        a.bind(lbl_guard_done);
    }

    // ---- Step D: Switch to guest stack and run wt_initialize ----
    a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 1);
    a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_HOST_RSP), Gp::Rsp);
    if layout.use_guard_pages {
        a.lea_rip_label(Gp::Rax, lbl_guard_oob);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_SP), Gp::Rsp);
    }
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP));
    a.mov_mr(true, Mem::base_disp(Gp::Rax, -8), Gp::Rsp);
    a.lea(true, Gp::Rsp, Mem::base_disp(Gp::Rax, -16));
    a.ldmxcsr_rip(RelocTarget::Rodata(ro.mxcsr_wasm));
    a.call_reloc(RelocTarget::Helper(HELPER_INITIALIZE));

    // Restore host stack, sync pinned global, clear in_call, restore host MXCSR.
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_GUEST_STACK_TOP));
    a.mov_rm(true, Gp::Rsp, Mem::base_disp(Gp::Rax, -8));
    if layout.use_guard_pages {
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rax);
    }
    emit_pinned_store(&mut a, module, layout);
    a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 0);
    a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));

    a.test_rr(false, Gp::R11, Gp::R11);
    a.jcc(Cond::Ne, lbl_fail_init_cleanup);

    a.mov_rr(true, Gp::Rax, Gp::R15);
    a.add_ri(true, Gp::Rsp, frame_bytes);
    a.pop(Gp::R15);
    a.pop(Gp::R14);
    a.pop(Gp::R13);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.ret();

    if layout.use_guard_pages {
        a.bind(lbl_guard_oob);
        if isa.has_avx2 || isa.has_avx512 {
            a.vzeroupper();
        }
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_GUARD_RESUME_PC), Gp::Rax);
        a.mov_mi8(Mem::base_disp(Gp::R15, OFF_IN_CALL), 0);
        a.ldmxcsr(Mem::base_disp(Gp::Rsp, 0));
        a.jmp(lbl_fail_init_cleanup);
    }

    // ---- Step E: Cleanup & error paths (trap byte saved BEFORE munmap syscalls!) ----
    a.bind(lbl_fail_isa);
    a.mov_mi8(Mem::base_disp(Gp::Rsp, 40), TRAP_UNSUPPORTED_ISA);
    a.jmp(lbl_fail_no_ctx);

    a.bind(lbl_fail_mem_limit);
    a.mov_mi8(Mem::base_disp(Gp::Rsp, 40), TRAP_MEM_LIMIT);
    a.jmp(lbl_fail_no_ctx);

    a.bind(lbl_fail_mem_too_large);
    a.mov_mi8(Mem::base_disp(Gp::Rsp, 40), TRAP_MEM_TOO_LARGE);
    a.jmp(lbl_fail_no_ctx);

    a.bind(lbl_fail_alloc_none);
    a.mov_mi8(Mem::base_disp(Gp::Rsp, 40), TRAP_ALLOC_FAILED);
    a.jmp(lbl_fail_no_ctx);

    a.bind(lbl_fail_alloc_cleanup);
    a.mov_mi8(Mem::base_disp(Gp::Rsp, 40), TRAP_ALLOC_FAILED);
    a.jmp(lbl_cleanup_ctx);

    a.bind(lbl_fail_init_cleanup);
    a.mov_ri32(Gp::Rax, u32::from(TRAP_UNREACHABLE));
    a.cmp_ri(false, Gp::R11, i32::from(INTERNAL_EXN_SIGNAL));
    a.cmovcc(Cond::E, false, Gp::R11, Gp::Rax);
    a.mov_mr8(Mem::base_disp(Gp::Rsp, 40), Gp::R11);

    a.bind(lbl_cleanup_ctx);
    emit_x64_cleanup_ctx(&mut a, Gp::R15, layout);

    a.bind(lbl_fail_no_ctx);
    a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rsp, 32));
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_ret_null);
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rsp, 40));
    a.mov_mr8(Mem::base(Gp::Rcx), Gp::Rax);
    a.bind(lbl_ret_null);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.add_ri(true, Gp::Rsp, frame_bytes);
    a.pop(Gp::R15);
    a.pop(Gp::R14);
    a.pop(Gp::R13);
    a.pop(Gp::R12);
    a.pop(Gp::Rbp);
    a.pop(Gp::Rbx);
    a.ret();

    if layout.use_guard_pages {
        // Chained Linux x86-64 SA_SIGINFO handler: (rdi=sig, rsi=siginfo_t*, rdx=ucontext_t*).
        // Exact Linux x86-64 ABI offsets: si_addr=+16; gregs[R11]=+64, [R14]=+88, [R15]=+96, [RSP]=+160, [RIP]=+168.
        // Preserves Rdi, Rsi, Rdx untouched along `.not_ours` for zero-frame tail-chaining!
        let lbl_not_ours = a.new_label();
        let lbl_wait_prev = a.new_label();
        let lbl_have_prev = a.new_label();
        let lbl_dfl_or_ign = a.new_label();
        let lbl_si_code_ready = a.new_label();
        let lbl_restore_dfl = a.new_label();
        let lbl_ret_dfl = a.new_label();
        a.bind(lbl_sig_handler);
        // 1. Check faulting RIP is strictly inside compiled guest Wasm functions [GuestCodeStart, GuestCodeEnd).
        a.mov_rm(true, Gp::R8, Mem::base_disp(Gp::Rdx, 168)); // ucontext RIP
        a.lea_rip(Gp::R9, RelocTarget::GuestCodeStart);
        a.cmp_rr(true, Gp::R8, Gp::R9);
        a.jcc(Cond::B, lbl_not_ours);
        a.lea_rip(Gp::R10, RelocTarget::GuestCodeEnd);
        a.cmp_rr(true, Gp::R8, Gp::R10);
        a.jcc(Cond::Ae, lbl_not_ours);

        // 2. Check Ctx (R15) != 0 and active per-invocation guard_resume_pc != 0.
        a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::Rdx, 96)); // ucontext R15 (Ctx*)
        a.test_rr(true, Gp::Rcx, Gp::Rcx);
        a.jcc(Cond::E, lbl_not_ours);
        a.mov_rm(true, Gp::R11, Mem::base_disp(Gp::Rcx, OFF_GUARD_RESUME_PC));
        a.test_rr(true, Gp::R11, Gp::R11);
        a.jcc(Cond::E, lbl_not_ours);

        // 3. Check mem_base (R14) != 0, R14 == ctx->mem_base, and (si_addr - mem_base) <u GUARD_RESERVE_BYTES.
        a.mov_rm(true, Gp::R8, Mem::base_disp(Gp::Rdx, 88)); // ucontext R14 (mem_base)
        a.test_rr(true, Gp::R8, Gp::R8);
        a.jcc(Cond::E, lbl_not_ours);
        a.cmp_rm(true, Gp::R8, Mem::base_disp(Gp::Rcx, OFF_MEM_BASE));
        a.jcc(Cond::Ne, lbl_not_ours);
        a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rsi, 16)); // siginfo si_addr
        a.sub_rr(true, Gp::Rax, Gp::R8);
        a.mov_ri64(Gp::R10, GUARD_RESERVE_BYTES);
        a.cmp_rr(true, Gp::Rax, Gp::R10);
        a.jcc(Cond::Ae, lbl_not_ours);

        // Confirmed guest guard-page OOB fault: redirect ucontext RIP/RSP/R11 and rt_sigreturn.
        a.mov_mr(true, Mem::base_disp(Gp::Rdx, 168), Gp::R11); // ucontext RIP = guard_resume_pc
        a.mov_rm(true, Gp::R9, Mem::base_disp(Gp::Rcx, OFF_GUARD_RESUME_SP));
        a.mov_mr(true, Mem::base_disp(Gp::Rdx, 160), Gp::R9); // ucontext RSP = guard_resume_sp
        a.mov_ri32(Gp::Rax, u32::from(TRAP_OOB));
        a.mov_mr(true, Mem::base_disp(Gp::Rdx, 64), Gp::Rax); // ucontext R11 = TRAP_OOB
        a.ret();

        a.bind(lbl_not_ours);
        a.lea_rip(Gp::R8, RelocTarget::GuardState);
        // Bounded spin on install_state == 1 so an async SIGSEGV hitting the installing thread
        // in the narrow post-syscall window cannot self-deadlock (prev_sa is already written).
        a.mov_ri32(Gp::Rcx, 1_000_000);
        a.bind(lbl_wait_prev);
        a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R8, 0));
        a.cmp_ri(true, Gp::Rax, 1);
        a.jcc(Cond::Ne, lbl_have_prev);
        a.sub_ri(false, Gp::Rcx, 1);
        a.jcc(Cond::E, lbl_have_prev);
        a.pause();
        a.jmp(lbl_wait_prev);
        a.bind(lbl_have_prev);
        a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R8, 8)); // prev_sa.sa_handler
        a.cmp_ri(true, Gp::Rax, 1);
        a.jcc(Cond::Be, lbl_dfl_or_ign);
        a.jmp_reg(Gp::Rax); // tail-chain to previous handler with original (rdi, rsi, rdx)!

        a.bind(lbl_dfl_or_ign);
        // Inspect siginfo_t.si_code (i32 at +8): <= 0 is software-sent (kill/tgkill/raise),
        // > 0 is a synchronous hardware fault.
        a.mov_ri32(Gp::R9, 1);
        a.test_rr(true, Gp::Rsi, Gp::Rsi);
        a.jcc(Cond::E, lbl_si_code_ready);
        a.mov_rm(false, Gp::R9, Mem::base_disp(Gp::Rsi, 8));
        a.bind(lbl_si_code_ready);
        // Software SIGSEGV with prev_sa == SIG_IGN (1): ignore without disarming guard pages.
        a.cmp_ri(true, Gp::Rax, 1);
        a.jcc(Cond::Ne, lbl_restore_dfl);
        a.test_rr(false, Gp::R9, Gp::R9);
        a.jcc(Cond::G, lbl_restore_dfl);
        a.ret();

        a.bind(lbl_restore_dfl);
        a.sub_ri(true, Gp::Rsp, 40);
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 0), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 8), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 16), Gp::Rax);
        a.mov_mr(true, Mem::base_disp(Gp::Rsp, 24), Gp::Rax);
        a.mov_ri32(Gp::Rdi, SIGSEGV);
        a.mov_rr(true, Gp::Rsi, Gp::Rsp);
        a.xor_rr(false, Gp::Rdx, Gp::Rdx);
        a.mov_ri32(Gp::R10, 8);
        a.mov_ri32(Gp::Rax, SYS_RT_SIGACTION);
        a.syscall();
        a.add_ri(true, Gp::Rsp, 40);
        // Hardware fault (si_code > 0): return so rt_sigreturn re-executes the faulting insn.
        // Note: Linux x86-64 `syscall` preserves R9.
        a.test_rr(false, Gp::R9, Gp::R9);
        a.jcc(Cond::G, lbl_ret_dfl);
        // Software SIGSEGV (si_code <= 0) under SIG_DFL: re-deliver via tgkill(pid, tid, SIGSEGV).
        a.mov_ri32(Gp::Rax, SYS_GETPID);
        a.syscall();
        a.mov_rr(true, Gp::R8, Gp::Rax);
        a.mov_ri32(Gp::Rax, SYS_GETTID);
        a.syscall();
        a.mov_rr(true, Gp::Rdi, Gp::R8);
        a.mov_rr(true, Gp::Rsi, Gp::Rax);
        a.mov_ri32(Gp::Rdx, SIGSEGV);
        a.mov_ri32(Gp::Rax, SYS_TGKILL);
        a.syscall();
        a.bind(lbl_ret_dfl);
        a.ret();

        a.bind(lbl_sig_restorer);
        a.mov_ri32(Gp::Rax, SYS_RT_SIGRETURN);
        a.syscall();
        a.ud2();
    }

    a.finish_labels()?;
    Ok(a)
}

/// Zeroes `[Rdi .. Rdi + Rcx)` when `Rcx != 0`, then emits `lfence`.
/// Clobbers ONLY `Rdi`, `Rcx`, `Rax` (preserves `Rsi` and callee-saved registers).
fn emit_x64_scrub_rdi_rcx(a: &mut Asm) {
    let lbl_done = a.new_label();
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::E, lbl_done);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.rep_stosb();
    a.lfence();
    a.bind(lbl_done);
}

/// Unmaps all handle-owned allocations (and scrubs the usable guest stack, committed linear
/// memory, extra memories, active dynamic tables, used exception slab, GC allocations, and `Ctx`
/// before `munmap` when `layout.spectre_mitigations` is enabled).
fn emit_x64_cleanup_ctx(a: &mut Asm, ctx_reg: Gp, layout: &CtxLayout) {
    let spectre = layout.spectre_mitigations;
    let lbl_no_stack = a.new_label();
    let lbl_no_mem = a.new_label();

    a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, OFF_GUEST_STACK_BASE));
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_no_stack);
    if spectre {
        let lbl_skip_stack_scrub = a.new_label();
        a.mov_rm(true, Gp::Rcx, Mem::base_disp(ctx_reg, OFF_GUEST_STACK_TOP));
        a.mov_rm(
            true,
            Gp::Rdx,
            Mem::base_disp(ctx_reg, OFF_GUEST_STACK_LOW_WATER),
        );
        a.test_rr(true, Gp::Rdx, Gp::Rdx);
        a.jcc(Cond::E, lbl_skip_stack_scrub);
        a.cmp_rr(true, Gp::Rdx, Gp::Rcx);
        a.jcc(Cond::Ae, lbl_skip_stack_scrub);
        a.lea(
            true,
            Gp::Rsi,
            Mem::base_disp(Gp::Rdi, GUEST_STACK_GUARD_BYTES as i32),
        );
        a.lea(
            true,
            Gp::Rax,
            Mem::base_disp(Gp::Rsi, GUEST_STACK_SCRUB_HEADROOM as i32),
        );
        a.cmp_rr(true, Gp::Rdx, Gp::Rax);
        a.lea(
            true,
            Gp::Rdi,
            Mem::base_disp(Gp::Rdx, -(GUEST_STACK_SCRUB_HEADROOM as i32)),
        );
        a.cmovcc(Cond::Be, true, Gp::Rdi, Gp::Rsi);
        a.sub_rr(true, Gp::Rcx, Gp::Rdi);
        emit_x64_scrub_rdi_rcx(a);
        a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, OFF_GUEST_STACK_BASE));
        a.bind(lbl_skip_stack_scrub);
    }
    a.mov_ri64(Gp::Rsi, GUEST_STACK_TOTAL_BYTES as u64);
    a.mov_ri32(Gp::Rax, SYS_MUNMAP);
    a.syscall();
    a.bind(lbl_no_stack);

    a.mov_rm(
        true,
        Gp::Rsi,
        Mem::base_disp(ctx_reg, OFF_MEM_RESERVE_BYTES),
    );
    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_no_mem);
    if spectre {
        a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, OFF_MEM_BASE));
        a.mov_rm(true, Gp::Rcx, Mem::base_disp(ctx_reg, OFF_MEM_LEN));
        emit_x64_scrub_rdi_rcx(a);
    }
    a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, OFF_MEM_BASE));
    a.mov_ri32(Gp::Rax, SYS_MUNMAP);
    a.syscall();
    a.bind(lbl_no_mem);

    for &desc_off in &layout.extra_mem_offs {
        let lbl_skip = a.new_label();
        a.mov_rm(true, Gp::Rsi, Mem::base_disp(ctx_reg, desc_off + 24));
        a.test_rr(true, Gp::Rsi, Gp::Rsi);
        a.jcc(Cond::E, lbl_skip);
        if spectre {
            a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, desc_off));
            a.mov_rm(true, Gp::Rcx, Mem::base_disp(ctx_reg, desc_off + 8));
            emit_x64_scrub_rdi_rcx(a);
        }
        a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, desc_off));
        a.mov_ri32(Gp::Rax, SYS_MUNMAP);
        a.syscall();
        a.bind(lbl_skip);
    }
    if let Some(exn_off) = layout.exn_state_off {
        let lbl_skip = a.new_label();
        a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, exn_off + 8));
        a.test_rr(true, Gp::Rdi, Gp::Rdi);
        a.jcc(Cond::E, lbl_skip);
        a.mov_ri64(Gp::Rsi, EXN_SLAB_BYTES as u64);
        if spectre {
            a.mov_rm(true, Gp::Rcx, Mem::base_disp(ctx_reg, exn_off + 16));
            a.cmp_rr(true, Gp::Rcx, Gp::Rsi);
            a.cmovcc(Cond::A, true, Gp::Rcx, Gp::Rsi);
            emit_x64_scrub_rdi_rcx(a);
            a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, exn_off + 8));
        }
        a.mov_ri32(Gp::Rax, SYS_MUNMAP);
        a.syscall();
        a.bind(lbl_skip);
    }
    for &(desc_off, _, _) in layout.dyn_tables.values() {
        let lbl_skip = a.new_label();
        a.mov_rm(true, Gp::Rsi, Mem::base_disp(ctx_reg, desc_off + 16));
        a.test_rr(true, Gp::Rsi, Gp::Rsi);
        a.jcc(Cond::E, lbl_skip);
        if spectre {
            a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, desc_off));
            a.mov_rm(false, Gp::Rcx, Mem::base_disp(ctx_reg, desc_off + 8));
            a.shl_imm(true, Gp::Rcx, 3);
            emit_x64_scrub_rdi_rcx(a);
        }
        a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, desc_off));
        a.mov_ri32(Gp::Rax, SYS_MUNMAP);
        a.syscall();
        a.bind(lbl_skip);
    }
    gc_rt::emit_gc_heap_cleanup(a, ctx_reg, layout);

    if let Some(ref pgo) = layout.pgo_gen {
        let lbl_skip = a.new_label();
        a.mov_rm(true, Gp::Rdi, Mem::base_disp(ctx_reg, pgo.ctx_ptr_off));
        a.test_rr(true, Gp::Rdi, Gp::Rdi);
        a.jcc(Cond::E, lbl_skip);
        a.mov_ri64(Gp::Rsi, pgo.alloc_bytes as u64);
        a.mov_ri32(Gp::Rax, SYS_MUNMAP);
        a.syscall();
        a.bind(lbl_skip);
    }

    // Load `OFF_HANDLE_ALLOC_BYTES` BEFORE scrubbing/unmapping `ctx_reg`!
    a.mov_rm(
        true,
        Gp::Rsi,
        Mem::base_disp(ctx_reg, OFF_HANDLE_ALLOC_BYTES),
    );
    if spectre {
        a.mov_rr(true, Gp::Rdi, ctx_reg);
        a.mov_rr(true, Gp::Rcx, Gp::Rsi);
        emit_x64_scrub_rdi_rcx(a);
    }
    a.mov_rr(true, Gp::Rdi, ctx_reg);
    a.mov_ri32(Gp::Rax, SYS_MUNMAP);
    a.syscall();
}

/// Allocates and initializes the `mmap`'d `WTPGO2` counter buffer (`--pgo-gen` only),
/// writing the 40-byte `WTPGO2` header and copying static `(func_bi, src_bb, dst_bb)` metadata
/// into each 20-byte edge entry. Clobbers Rax, Rcx, Rdx, Rdi, Rsi, R8, R9, R10, R11.
pub(crate) fn emit_x64_init_pgo_buffer(
    a: &mut Asm,
    ctx_reg: Gp,
    pgo: &super::super::PgoGenLayout,
    lbl_fail_alloc: super::super::asm::Label,
) {
    a.xor_rr(false, Gp::Rdi, Gp::Rdi);
    a.mov_ri64(Gp::Rsi, pgo.alloc_bytes as u64);
    a.mov_ri32(Gp::Rdx, PROT_RW);
    a.mov_ri32(Gp::R10, MAP_PRIVATE_ANON);
    a.mov_ri64(Gp::R8, u64::MAX);
    a.xor_rr(false, Gp::R9, Gp::R9);
    a.mov_ri32(Gp::Rax, SYS_MMAP);
    a.syscall();
    a.cmp_ri(true, Gp::Rax, -4095);
    a.jcc(Cond::Ae, lbl_fail_alloc);
    a.mov_mr(true, Mem::base_disp(ctx_reg, pgo.ctx_ptr_off), Gp::Rax);
    // Write 40-byte WTPGO2 header:
    //   +0: magic, +8: n_defs, +12: n_ci_sites, +16: module_hash_lo,
    //   +24: n_edges, +28: flags_reserved (0), +32: reserved2 (0).
    a.mov_ri64(Gp::Rcx, crate::pgo::WTPGO2_MAGIC_U64);
    a.mov_mr(true, Mem::base_disp(Gp::Rax, 0), Gp::Rcx);
    a.mov_mi32(false, Mem::base_disp(Gp::Rax, 8), pgo.n_defs as i32);
    a.mov_mi32(false, Mem::base_disp(Gp::Rax, 12), pgo.n_ci_sites as i32);
    a.mov_ri64(Gp::Rcx, pgo.module_hash_lo);
    a.mov_mr(true, Mem::base_disp(Gp::Rax, 16), Gp::Rcx);
    a.mov_mi32(false, Mem::base_disp(Gp::Rax, 24), pgo.n_edges as i32);
    a.mov_mi32(false, Mem::base_disp(Gp::Rax, 28), 0);
    a.xor_rr(false, Gp::Rcx, Gp::Rcx);
    a.mov_mr(true, Mem::base_disp(Gp::Rax, 32), Gp::Rcx);
    // Initialize static `(func_bi, src_bb, dst_bb)` headers for all 20-byte edge counters.
    if pgo.n_edges > 0 {
        let edge_base = (crate::pgo::WTPGO2_HEADER_BYTES as u64)
            + u64::from(pgo.n_defs) * 8
            + u64::from(pgo.n_ci_sites) * (crate::pgo::WTPGO2_CI_SITE_BYTES as u64);
        a.mov_ri64(Gp::Rdi, edge_base);
        a.add_rr(true, Gp::Rdi, Gp::Rax);
        a.lea_rip(Gp::Rsi, RelocTarget::Rodata(pgo.edge_meta_ro_off));
        a.mov_ri32(Gp::Rcx, pgo.n_edges);
        let lbl_edge_init = a.new_label();
        a.bind(lbl_edge_init);
        a.mov_rm(true, Gp::Rdx, Mem::base_disp(Gp::Rsi, 0));
        a.mov_mr(true, Mem::base_disp(Gp::Rdi, 0), Gp::Rdx);
        a.mov_rm(false, Gp::Rdx, Mem::base_disp(Gp::Rsi, 8));
        a.mov_mr(false, Mem::base_disp(Gp::Rdi, 8), Gp::Rdx);
        a.add_ri(true, Gp::Rsi, 12);
        a.add_ri(true, Gp::Rdi, crate::pgo::WTPGO2_EDGE_ENTRY_BYTES as i32);
        a.sub_ri(false, Gp::Rcx, 1);
        a.jcc(Cond::Ne, lbl_edge_init);
    }
}

/// Normalizes `CiSiteV2` polymorphic slots (descending rank, exact `n_targets`, `top_hits`,
/// `top_target`) and flushes the `WTPGO2` profile buffer to `pgo.path_ro_off` on clean exit.
/// Clobbers Rax, Rcx, Rdx, Rdi, Rsi, R8, R9, R10, R11; preserves callee-saved `ctx_reg`.
pub(crate) fn emit_x64_flush_pgo_profile(
    a: &mut Asm,
    ctx_reg: Gp,
    pgo: &super::super::PgoGenLayout,
) {
    let lbl_done = a.new_label();
    a.mov_rm(true, Gp::R8, Mem::base_disp(ctx_reg, pgo.ctx_ptr_off));
    a.test_rr(true, Gp::R8, Gp::R8);
    a.jcc(Cond::E, lbl_done);
    // Normalize every 64-byte CiSiteV2 slot: sort 3 targets descending by hits, compact
    // `n_targets` to nonzero slots, zero unused slots, and update `top_hits` / `top_target`.
    if pgo.n_ci_sites > 0 {
        let ci_base = (crate::pgo::WTPGO2_HEADER_BYTES as u64) + u64::from(pgo.n_defs) * 8;
        a.mov_ri64(Gp::R9, ci_base);
        a.add_rr(true, Gp::R9, Gp::R8);
        a.mov_ri32(Gp::R10, pgo.n_ci_sites);
        let lbl_ci_loop = a.new_label();
        a.bind(lbl_ci_loop);
        let emit_swap_if_less = |a: &mut Asm, i: i32, j: i32| {
            let lbl_noswap = a.new_label();
            let hi = 40 + i * 8;
            let hj = 40 + j * 8;
            let fi = 24 + i * 4;
            let fj = 24 + j * 4;
            a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R9, hi));
            a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::R9, hj));
            a.cmp_rr(true, Gp::Rax, Gp::Rcx);
            a.jcc(Cond::Ae, lbl_noswap);
            a.mov_mr(true, Mem::base_disp(Gp::R9, hi), Gp::Rcx);
            a.mov_mr(true, Mem::base_disp(Gp::R9, hj), Gp::Rax);
            a.mov_rm(false, Gp::Rdx, Mem::base_disp(Gp::R9, fi));
            a.mov_rm(false, Gp::R11, Mem::base_disp(Gp::R9, fj));
            a.mov_mr(false, Mem::base_disp(Gp::R9, fi), Gp::R11);
            a.mov_mr(false, Mem::base_disp(Gp::R9, fj), Gp::Rdx);
            a.bind(lbl_noswap);
        };
        emit_swap_if_less(a, 0, 1);
        emit_swap_if_less(a, 1, 2);
        emit_swap_if_less(a, 0, 1);
        // Count nonzero sorted slots -> Edx, clearing func IDs of 0-hit slots.
        a.xor_rr(false, Gp::Rdx, Gp::Rdx);
        for k in 0..3i32 {
            let lbl_zero = a.new_label();
            let lbl_next = a.new_label();
            a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R9, 40 + k * 8));
            a.test_rr(true, Gp::Rax, Gp::Rax);
            a.jcc(Cond::E, lbl_zero);
            a.add_ri(false, Gp::Rdx, 1);
            a.jmp(lbl_next);
            a.bind(lbl_zero);
            a.mov_mi32(false, Mem::base_disp(Gp::R9, 24 + k * 4), 0);
            a.bind(lbl_next);
        }
        a.mov_mr(false, Mem::base_disp(Gp::R9, 20), Gp::Rdx);
        // Mirror top slot into top_hits (+8) and top_target (+16).
        a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R9, 40));
        a.mov_mr(true, Mem::base_disp(Gp::R9, 8), Gp::Rax);
        a.mov_rm(false, Gp::Rax, Mem::base_disp(Gp::R9, 24));
        a.mov_mr(false, Mem::base_disp(Gp::R9, 16), Gp::Rax);
        a.add_ri(true, Gp::R9, crate::pgo::WTPGO2_CI_SITE_BYTES as i32);
        a.sub_ri(false, Gp::R10, 1);
        a.jcc(Cond::Ne, lbl_ci_loop);
    }
    // fd = openat(AT_FDCWD, path_ro, O_WRONLY|O_CREAT|O_TRUNC, 0o600)
    a.mov_ri64(Gp::Rdi, i64::from(AT_FDCWD_I32) as u64);
    a.lea_rip(Gp::Rsi, RelocTarget::Rodata(pgo.path_ro_off));
    a.mov_ri32(Gp::Rdx, O_WRONLY_CREAT_TRUNC);
    a.mov_ri32(Gp::R10, 0o600);
    a.mov_ri32(Gp::Rax, SYS_OPENAT);
    a.syscall();
    a.cmp_ri(true, Gp::Rax, 0);
    a.jcc(Cond::L, lbl_done);
    // R9 = fd, R8 = ptr, R10 = remaining bytes
    a.mov_rr(true, Gp::R9, Gp::Rax);
    a.mov_ri64(Gp::R10, pgo.payload_bytes as u64);
    let lbl_wloop = a.new_label();
    let lbl_close = a.new_label();
    a.bind(lbl_wloop);
    a.test_rr(true, Gp::R10, Gp::R10);
    a.jcc(Cond::E, lbl_close);
    a.mov_rr(true, Gp::Rdi, Gp::R9);
    a.mov_rr(true, Gp::Rsi, Gp::R8);
    a.mov_rr(true, Gp::Rdx, Gp::R10);
    a.mov_ri32(Gp::Rax, SYS_WRITE);
    a.syscall();
    // Retry on EINTR (-4), stop on <= 0.
    a.cmp_ri(true, Gp::Rax, -4);
    a.jcc(Cond::E, lbl_wloop);
    a.cmp_ri(true, Gp::Rax, 0);
    a.jcc(Cond::Le, lbl_close);
    a.add_rr(true, Gp::R8, Gp::Rax);
    a.sub_rr(true, Gp::R10, Gp::Rax);
    a.jmp(lbl_wloop);
    a.bind(lbl_close);
    a.mov_rr(true, Gp::Rdi, Gp::R9);
    a.mov_ri32(Gp::Rax, SYS_CLOSE);
    a.syscall();
    a.bind(lbl_done);
}

pub(super) fn emit_export_drop(layout: &CtxLayout) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(192);
    let lbl_done = a.new_label();

    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_done);
    // Defense-in-depth: refuse to unmap while a call is active on this handle!
    a.movzx_rm8(false, Gp::Rax, Mem::base_disp(Gp::Rdi, OFF_IN_CALL));
    a.test_rr(false, Gp::Rax, Gp::Rax);
    a.jcc(Cond::Ne, lbl_done);

    a.push(Gp::Rbx);
    a.mov_rr(true, Gp::Rbx, Gp::Rdi);
    if let Some(ref pgo) = layout.pgo_gen {
        emit_x64_flush_pgo_profile(&mut a, Gp::Rbx, pgo);
    }
    emit_x64_cleanup_ctx(&mut a, Gp::Rbx, layout);
    a.pop(Gp::Rbx);
    a.bind(lbl_done);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}
