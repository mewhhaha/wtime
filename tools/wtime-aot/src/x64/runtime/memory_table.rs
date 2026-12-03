//! Memory growth, bulk memory (`memory.copy`/`fill`/`init`), multi-memory,
//! and dynamic table (`table.init`/`copy`/`grow`/`fill`) x86-64 runtime helpers.

use super::super::asm::{Asm, Cond, Gp, Mem, RelocTarget, Xmm};
use super::super::{
    HELPER_GROW_CORE, OFF_MEM_BASE, OFF_MEM_LEN, OFF_MEM_MAX_PAGES, TRAP_OOB, TRAP_TABLE_OOB, gc_rt,
};
use super::{MprotectSiteMarker, PROT_RW, RuntimeTestHooks, SYS_MPROTECT, emit_mprotect_syscall};

/// Shared syscall-only `grow_core(R15 = Ctx*, Rdi = delta: u64) -> Rax (old_pages | -1i64)`.
/// Updates `ctx->mem_len` (and `R13` when `!fixed_mem`) ONLY after `mprotect` succeeds;
/// never touches `R14`, `Xmm*`, or (when `fixed_mem`) `R13`.
pub fn emit_helper_grow_core(
    fixed_mem: bool,
    page_size_log2: u8,
    hooks: RuntimeTestHooks,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(160);
    let lbl_ok = a.new_label();
    let lbl_fail = a.new_label();

    // old_pages = ctx->mem_len >> page_size_log2
    a.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
    if page_size_log2 != 0 {
        a.shr_imm(true, Gp::Rax, page_size_log2);
    }

    // delta == 0 -> return old_pages immediately without mprotect.
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_ok);

    if fixed_mem {
        // Fixed-size memory (`min == max`): any non-zero grow always fails without touching R13.
        a.jmp(lbl_fail);
    } else {
        // Wrap-proof unsigned 64-bit check: delta <= max_pages && old_pages <= max_pages - delta
        a.mov_rm(true, Gp::Rcx, Mem::base_disp(Gp::R15, OFF_MEM_MAX_PAGES));
        a.cmp_rr(true, Gp::Rdi, Gp::Rcx);
        a.jcc(Cond::A, lbl_fail);
        a.sub_rr(true, Gp::Rcx, Gp::Rdi);
        a.cmp_rr(true, Gp::Rax, Gp::Rcx);
        a.jcc(Cond::A, lbl_fail);

        // Save old_pages in R8, delta_bytes = delta << page_size_log2 in R9.
        a.mov_rr(true, Gp::R8, Gp::Rax);
        a.mov_rr(true, Gp::R9, Gp::Rdi);
        if page_size_log2 != 0 {
            a.shl_imm(true, Gp::R9, page_size_log2);

            // mprotect(ctx->mem_base + old_len, delta_bytes, PROT_READ | PROT_WRITE)
            a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
            a.add_rr(true, Gp::Rdi, Gp::R13);
            a.mov_rr(true, Gp::Rsi, Gp::R9);
            a.mov_ri32(Gp::Rdx, PROT_RW);
            emit_mprotect_syscall(&mut a, hooks, MprotectSiteMarker::grow_memory());
            a.cmp_ri(true, Gp::Rax, -4095);
            a.jcc(Cond::Ae, lbl_fail);
        } else {
            // Custom 1-byte pages: commit OS 4 KiB pages on demand while keeping exact byte limit in R13/OFF_MEM_LEN.
            // old_commit = align_up(old_len, 4096) in R10; new_commit = align_up(old_len + delta, 4096) in Rsi.
            let lbl_skip_mprotect = a.new_label();
            a.lea(true, Gp::R10, Mem::base_disp(Gp::R8, 4095));
            a.and_ri(true, Gp::R10, !4095i32);
            a.lea(true, Gp::Rsi, Mem::indexed(Gp::R8, Gp::R9, 1, 4095));
            a.and_ri(true, Gp::Rsi, !4095i32);
            a.sub_rr(true, Gp::Rsi, Gp::R10);
            a.jcc(Cond::E, lbl_skip_mprotect);

            a.mov_rm(true, Gp::Rdi, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
            a.add_rr(true, Gp::Rdi, Gp::R10);
            a.mov_ri32(Gp::Rdx, PROT_RW);
            emit_mprotect_syscall(&mut a, hooks, MprotectSiteMarker::grow_memory());
            a.cmp_ri(true, Gp::Rax, -4095);
            a.jcc(Cond::Ae, lbl_fail);
            a.bind(lbl_skip_mprotect);
        }

        // Commit new mem_len to both R13 and ctx->mem_len.
        a.add_rr(true, Gp::R13, Gp::R9);
        a.mov_mr(true, Mem::base_disp(Gp::R15, OFF_MEM_LEN), Gp::R13);
        a.mov_rr(true, Gp::Rax, Gp::R8);
    }
    a.bind(lbl_ok);
    a.ret();

    a.bind(lbl_fail);
    a.mov_ri64(Gp::Rax, u64::MAX);
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

/// Wasm `memory.grow(Rdi = delta) -> Rax (old_pages | -1)`.
pub fn emit_helper_mem_grow(memory64: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(32);
    if !memory64 {
        a.mov_rr(false, Gp::Rdi, Gp::Rdi);
    }
    a.sub_ri(true, Gp::Rsp, 8);
    a.call_reloc(RelocTarget::Helper(HELPER_GROW_CORE));
    a.add_ri(true, Gp::Rsp, 8);
    if !memory64 {
        // Preserve I32 zero-extension invariant: failure becomes 0x0000_0000_ffff_ffff.
        a.mov_rr(false, Gp::Rax, Gp::Rax);
    }
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Wasm `memory.copy(Rdi = dst, Rsi = src, Rdx = len) -> R11d = 0 | TRAP_OOB`.
pub fn emit_helper_mem_copy(fixed_mem: bool, memory64: bool, spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(256);
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();

    if !memory64 {
        // Defensive 32-bit zero extension.
        a.mov_rr(false, Gp::Rdi, Gp::Rdi);
        a.mov_rr(false, Gp::Rsi, Gp::Rsi);
        a.mov_rr(false, Gp::Rdx, Gp::Rdx);
    }

    let len_reg = if fixed_mem {
        a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
        Gp::R10
    } else {
        Gp::R13
    };

    // Bounds checks FIRST (even when len == 0!).
    if memory64 {
        a.mov_rr(true, Gp::Rax, Gp::Rdi);
        a.add_rr(true, Gp::Rax, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::Rax, len_reg);
        a.jcc(Cond::A, lbl_oob);
        a.mov_rr(true, Gp::Rcx, Gp::Rsi);
        a.add_rr(true, Gp::Rcx, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::Rcx, len_reg);
        a.jcc(Cond::A, lbl_oob);
    } else {
        a.lea(true, Gp::Rax, Mem::indexed(Gp::Rdi, Gp::Rdx, 1, 0));
        a.cmp_rr(true, Gp::Rax, len_reg);
        a.jcc(Cond::A, lbl_oob);
        a.lea(true, Gp::Rcx, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, 0));
        a.cmp_rr(true, Gp::Rcx, len_reg);
        a.jcc(Cond::A, lbl_oob);
    }

    // Early return on len == 0 or dst == src BEFORE touching R14.
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);
    a.cmp_rr(true, Gp::Rdi, Gp::Rsi);
    a.jcc(Cond::E, lbl_ok);

    if spectre {
        // Serialize bounds and len == 0 checks before any memory access, and avoid
        // negative-offset head/tail size-dispatch tricks that could speculate past edges.
        let lbl_fwd_rep = a.new_label();
        let lbl_bwd1 = a.new_label();
        a.lfence();
        a.cmp_rr(true, Gp::Rdi, Gp::Rsi);
        a.jcc(Cond::B, lbl_fwd_rep);
        a.cmp_rr(true, Gp::Rdi, Gp::Rcx);
        a.jcc(Cond::Ae, lbl_fwd_rep);
        // Overlapping backward copy (fenced against loop-exit underflow speculation).
        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.add_rr(true, Gp::Rsi, Gp::R14);
        a.mov_rr(true, Gp::Rcx, Gp::Rdx);
        a.bind(lbl_bwd1);
        a.lfence();
        a.sub_ri(true, Gp::Rcx, 1);
        a.movzx_rm8(false, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::Rcx, 1, 0));
        a.mov_mr8(Mem::indexed(Gp::Rdi, Gp::Rcx, 1, 0), Gp::Rax);
        a.test_rr(true, Gp::Rcx, Gp::Rcx);
        a.jcc(Cond::Ne, lbl_bwd1);
        a.jmp(lbl_ok);

        a.bind(lbl_fwd_rep);
        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.add_rr(true, Gp::Rsi, Gp::R14);
        a.mov_rr(true, Gp::Rcx, Gp::Rdx);
        a.rep_movsb();
    } else {
        let lbl_le15 = a.new_label();
        let lbl_le7 = a.new_label();
        let lbl_le3 = a.new_label();
        let lbl_one = a.new_label();
        let lbl_large = a.new_label();
        let lbl_fwd = a.new_label();
        let lbl_bwd16 = a.new_label();
        let lbl_bwd1_check = a.new_label();
        let lbl_bwd1 = a.new_label();

        // Fast overlap-safe small copies (`len <= 32`): load both head and tail BEFORE storing either!
        a.cmp_ri(true, Gp::Rdx, 32);
        a.jcc(Cond::A, lbl_large);
        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.add_rr(true, Gp::Rsi, Gp::R14);
        a.cmp_ri(true, Gp::Rdx, 16);
        a.jcc(Cond::B, lbl_le15);
        // 16..=32 bytes: overlap-safe 2x XMM load then 2x store.
        a.movdqu_xm(Xmm::Xmm14, Mem::base(Gp::Rsi));
        a.movdqu_xm(Xmm::Xmm15, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, -16));
        a.movdqu_mx(Mem::base(Gp::Rdi), Xmm::Xmm14);
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -16), Xmm::Xmm15);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_le15);
        a.cmp_ri(true, Gp::Rdx, 8);
        a.jcc(Cond::B, lbl_le7);
        // 8..=15 bytes: overlap-safe 2x 64-bit load then 2x store.
        a.mov_rm(true, Gp::Rax, Mem::base(Gp::Rsi));
        a.mov_rm(true, Gp::Rcx, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, -8));
        a.mov_mr(true, Mem::base(Gp::Rdi), Gp::Rax);
        a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -8), Gp::Rcx);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_le7);
        a.cmp_ri(true, Gp::Rdx, 4);
        a.jcc(Cond::B, lbl_le3);
        // 4..=7 bytes: overlap-safe 2x 32-bit load then 2x store.
        a.mov_rm(false, Gp::Rax, Mem::base(Gp::Rsi));
        a.mov_rm(false, Gp::Rcx, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, -4));
        a.mov_mr(false, Mem::base(Gp::Rdi), Gp::Rax);
        a.mov_mr(false, Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -4), Gp::Rcx);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_le3);
        a.cmp_ri(true, Gp::Rdx, 1);
        a.jcc(Cond::E, lbl_one);
        // 2..=3 bytes: overlap-safe 16-bit head + 8-bit tail.
        a.movzx_rm16(false, Gp::Rax, Mem::base(Gp::Rsi));
        a.movzx_rm8(false, Gp::Rcx, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, -1));
        a.mov_mr16(Mem::base(Gp::Rdi), Gp::Rax);
        a.mov_mr8(Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -1), Gp::Rcx);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_one);
        a.movzx_rm8(false, Gp::Rax, Mem::base(Gp::Rsi));
        a.mov_mr8(Mem::base(Gp::Rdi), Gp::Rax);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        // Large copy (`len > 32`): forward if `dst < src || dst >= src + len` (`rcx == src + len`).
        a.bind(lbl_large);
        a.cmp_rr(true, Gp::Rdi, Gp::Rsi);
        a.jcc(Cond::B, lbl_fwd);
        a.cmp_rr(true, Gp::Rdi, Gp::Rcx);
        a.jcc(Cond::Ae, lbl_fwd);

        // Large overlapping backward copy: 16-byte XMM14 chunks then byte tail.
        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.add_rr(true, Gp::Rsi, Gp::R14);
        a.mov_rr(true, Gp::Rcx, Gp::Rdx);
        a.bind(lbl_bwd16);
        a.sub_ri(true, Gp::Rcx, 16);
        a.movdqu_xm(Xmm::Xmm14, Mem::indexed(Gp::Rsi, Gp::Rcx, 1, 0));
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rcx, 1, 0), Xmm::Xmm14);
        a.cmp_ri(true, Gp::Rcx, 16);
        a.jcc(Cond::Ae, lbl_bwd16);
        a.bind(lbl_bwd1_check);
        a.test_rr(true, Gp::Rcx, Gp::Rcx);
        a.jcc(Cond::E, lbl_ok);
        a.bind(lbl_bwd1);
        a.sub_ri(true, Gp::Rcx, 1);
        a.movzx_rm8(false, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::Rcx, 1, 0));
        a.mov_mr8(Mem::indexed(Gp::Rdi, Gp::Rcx, 1, 0), Gp::Rax);
        a.test_rr(true, Gp::Rcx, Gp::Rcx);
        a.jcc(Cond::Ne, lbl_bwd1);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_fwd);
        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.add_rr(true, Gp::Rsi, Gp::R14);
        // For medium forward copies (`33..=1024` B), a 32-byte XMM14/XMM15 loop avoids `rep movsb`'s
        // microcode startup latency; larger copies or tight forward overlaps (`0 < src - dst < 32`)
        // use `rep movsb`.
        let lbl_fwd_rep = a.new_label();
        let lbl_fwd32 = a.new_label();
        let lbl_fwd_tail = a.new_label();
        a.cmp_ri(true, Gp::Rdx, 1024);
        a.jcc(Cond::A, lbl_fwd_rep);
        // `lbl_fwd_tail` loads `[src + len - 32 .. src + len]` after `lbl_fwd32` may have written up
        // to `dst + len - 2`. That is overlap-safe iff the ranges are disjoint (`dst >= src + len`, so
        // `(src - dst) as u64 >= 2^64 - 4 GiB >= 32`) or `src - dst >= 32`.
        a.mov_rr(true, Gp::Rax, Gp::Rsi);
        a.sub_rr(true, Gp::Rax, Gp::Rdi);
        a.cmp_ri(true, Gp::Rax, 32);
        a.jcc(Cond::B, lbl_fwd_rep);
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.lea(true, Gp::R8, Mem::base_disp(Gp::Rdx, -32)); // len > 32, so r8 >= 1
        a.bind(lbl_fwd32);
        a.movdqu_xm(Xmm::Xmm14, Mem::indexed(Gp::Rsi, Gp::Rcx, 1, 0));
        a.movdqu_xm(Xmm::Xmm15, Mem::indexed(Gp::Rsi, Gp::Rcx, 1, 16));
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rcx, 1, 0), Xmm::Xmm14);
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rcx, 1, 16), Xmm::Xmm15);
        a.add_ri(true, Gp::Rcx, 32);
        a.cmp_rr(true, Gp::Rcx, Gp::R8);
        a.jcc(Cond::B, lbl_fwd32);
        a.bind(lbl_fwd_tail);
        // Final overlapping 32-byte tail `[len - 32 .. len]` finishes any remainder `1..=32` in 4 insns.
        a.movdqu_xm(Xmm::Xmm14, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, -32));
        a.movdqu_xm(Xmm::Xmm15, Mem::indexed(Gp::Rsi, Gp::Rdx, 1, -16));
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -32), Xmm::Xmm14);
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -16), Xmm::Xmm15);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_fwd_rep);
        a.mov_rr(true, Gp::Rcx, Gp::Rdx);
        a.rep_movsb();
    }

    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();

    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_OOB));
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

/// Wasm `memory.fill(Rdi = dst, Rsi = val: u32, Rdx = len) -> R11d = 0 | TRAP_OOB`.
pub fn emit_helper_mem_fill(fixed_mem: bool, memory64: bool, spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(192);
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();

    if !memory64 {
        a.mov_rr(false, Gp::Rdi, Gp::Rdi);
        a.mov_rr(false, Gp::Rdx, Gp::Rdx);
    }

    let len_reg = if fixed_mem {
        a.mov_rm(true, Gp::R10, Mem::base_disp(Gp::R15, OFF_MEM_LEN));
        Gp::R10
    } else {
        Gp::R13
    };

    // Bounds check FIRST (even when len == 0!).
    if memory64 {
        a.mov_rr(true, Gp::Rax, Gp::Rdi);
        a.add_rr(true, Gp::Rax, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::Rax, len_reg);
        a.jcc(Cond::A, lbl_oob);
    } else {
        a.lea(true, Gp::Rax, Mem::indexed(Gp::Rdi, Gp::Rdx, 1, 0));
        a.cmp_rr(true, Gp::Rax, len_reg);
        a.jcc(Cond::A, lbl_oob);
    }

    // Early return on len == 0 BEFORE touching R14.
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);

    if spectre {
        a.lfence();
        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.mov_rr(false, Gp::Rax, Gp::Rsi);
        a.mov_rr(true, Gp::Rcx, Gp::Rdx);
        a.rep_stosb();
    } else {
        let lbl_large = a.new_label();
        let lbl_le15 = a.new_label();
        let lbl_le7 = a.new_label();
        let lbl_le3 = a.new_label();
        let lbl_one = a.new_label();

        a.add_rr(true, Gp::Rdi, Gp::R14);
        a.cmp_ri(true, Gp::Rdx, 32);
        a.jcc(Cond::A, lbl_large);

        // Fast small fill (`len <= 32`): broadcast byte into 64-bit Rax.
        a.movzx_rr8(Gp::Rax, Gp::Rsi);
        a.mov_ri64(Gp::Rcx, 0x0101_0101_0101_0101);
        a.imul_rr(true, Gp::Rax, Gp::Rcx);

        a.cmp_ri(true, Gp::Rdx, 16);
        a.jcc(Cond::B, lbl_le15);
        a.movq_xr(Xmm::Xmm14, Gp::Rax);
        a.punpcklqdq(Xmm::Xmm14, Xmm::Xmm14);
        a.movdqu_mx(Mem::base(Gp::Rdi), Xmm::Xmm14);
        a.movdqu_mx(Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -16), Xmm::Xmm14);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_le15);
        a.cmp_ri(true, Gp::Rdx, 8);
        a.jcc(Cond::B, lbl_le7);
        a.mov_mr(true, Mem::base(Gp::Rdi), Gp::Rax);
        a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -8), Gp::Rax);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_le7);
        a.cmp_ri(true, Gp::Rdx, 4);
        a.jcc(Cond::B, lbl_le3);
        a.mov_mr(false, Mem::base(Gp::Rdi), Gp::Rax);
        a.mov_mr(false, Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -4), Gp::Rax);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_le3);
        a.cmp_ri(true, Gp::Rdx, 1);
        a.jcc(Cond::E, lbl_one);
        a.mov_mr16(Mem::base(Gp::Rdi), Gp::Rax);
        a.mov_mr8(Mem::indexed(Gp::Rdi, Gp::Rdx, 1, -1), Gp::Rax);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_one);
        a.mov_mr8(Mem::base(Gp::Rdi), Gp::Rax);
        a.xor_rr(false, Gp::R11, Gp::R11);
        a.ret();

        a.bind(lbl_large);
        a.mov_rr(false, Gp::Rax, Gp::Rsi);
        a.mov_rr(true, Gp::Rcx, Gp::Rdx);
        a.rep_stosb();
    }

    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();

    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_OOB));
    a.ret();

    a.finish_labels()?;
    Ok(a)
}

/// Multi-memory `memory.grow(Rdi = delta, Rsi = desc_off, Rdx = page_size_log2) -> Rax (old_pages | u64::MAX)`.
pub(super) fn emit_helper_extra_mem_grow() -> Result<Asm, String> {
    let mut a = Asm::with_capacity(224);
    let lbl_ok = a.new_label();
    let lbl_fail = a.new_label();
    let lbl_ps0 = a.new_label();
    let lbl_ps0_commit = a.new_label();

    a.mov_rm(true, Gp::R10, Mem::indexed(Gp::R15, Gp::Rsi, 1, 8)); // old_len
    a.mov_rr(true, Gp::Rax, Gp::R10);
    a.test_rr(false, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ps0);

    // Standard 64 KiB page path (`page_size_log2 == 16`).
    a.shr_imm(true, Gp::Rax, 16); // old_pages
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_ok);
    a.mov_rm(true, Gp::Rcx, Mem::indexed(Gp::R15, Gp::Rsi, 1, 16)); // max_pages
    a.cmp_rr(true, Gp::Rdi, Gp::Rcx);
    a.jcc(Cond::A, lbl_fail);
    a.sub_rr(true, Gp::Rcx, Gp::Rdi);
    a.cmp_rr(true, Gp::Rax, Gp::Rcx);
    a.jcc(Cond::A, lbl_fail);
    // Preserve across Linux syscall: R8 = old_pages, R9 = delta_bytes, R10 = desc_off!
    a.mov_rr(true, Gp::R8, Gp::Rax);
    a.mov_rr(true, Gp::R9, Gp::Rdi);
    a.shl_imm(true, Gp::R9, 16);
    a.mov_rr(true, Gp::Rdi, Gp::R10); // old_len
    a.mov_rr(true, Gp::R10, Gp::Rsi); // desc_off
    a.add_rm(true, Gp::Rdi, Mem::indexed(Gp::R15, Gp::R10, 1, 0)); // base + old_len
    a.mov_rr(true, Gp::Rsi, Gp::R9);
    a.mov_ri32(Gp::Rdx, PROT_RW);
    a.mov_ri32(Gp::Rax, SYS_MPROTECT);
    a.syscall();
    a.cmp_ri(true, Gp::Rax, -4095);
    a.jcc(Cond::Ae, lbl_fail);
    a.mov_rm(true, Gp::Rcx, Mem::indexed(Gp::R15, Gp::R10, 1, 8));
    a.add_rr(true, Gp::Rcx, Gp::R9);
    a.mov_mr(true, Mem::indexed(Gp::R15, Gp::R10, 1, 8), Gp::Rcx);
    a.mov_rr(true, Gp::Rax, Gp::R8);
    a.jmp(lbl_ok);

    // Custom 1-byte page path (`page_size_log2 == 0`): OS 4 KiB page-aligned mprotect.
    a.bind(lbl_ps0);
    a.test_rr(true, Gp::Rdi, Gp::Rdi);
    a.jcc(Cond::E, lbl_ok);
    a.mov_rm(true, Gp::Rcx, Mem::indexed(Gp::R15, Gp::Rsi, 1, 16)); // max_pages
    a.cmp_rr(true, Gp::Rdi, Gp::Rcx);
    a.jcc(Cond::A, lbl_fail);
    a.sub_rr(true, Gp::Rcx, Gp::Rdi);
    a.cmp_rr(true, Gp::Rax, Gp::Rcx);
    a.jcc(Cond::A, lbl_fail);
    a.mov_rr(true, Gp::R8, Gp::Rax); // old_len == old_pages
    a.mov_rr(true, Gp::R9, Gp::Rdi); // delta == delta_bytes
    a.mov_rr(true, Gp::R10, Gp::Rsi); // desc_off
    a.lea(true, Gp::Rcx, Mem::base_disp(Gp::R8, 4095));
    a.and_ri(true, Gp::Rcx, !4095i32); // old_commit
    a.lea(true, Gp::Rsi, Mem::indexed(Gp::R8, Gp::R9, 1, 4095));
    a.and_ri(true, Gp::Rsi, !4095i32); // new_commit
    a.sub_rr(true, Gp::Rsi, Gp::Rcx); // delta_commit
    a.jcc(Cond::E, lbl_ps0_commit);
    a.mov_rm(true, Gp::Rdi, Mem::indexed(Gp::R15, Gp::R10, 1, 0));
    a.add_rr(true, Gp::Rdi, Gp::Rcx);
    a.mov_ri32(Gp::Rdx, PROT_RW);
    a.mov_ri32(Gp::Rax, SYS_MPROTECT);
    a.syscall();
    a.cmp_ri(true, Gp::Rax, -4095);
    a.jcc(Cond::Ae, lbl_fail);
    a.bind(lbl_ps0_commit);
    a.lea(true, Gp::Rcx, Mem::indexed(Gp::R8, Gp::R9, 1, 0));
    a.mov_mr(true, Mem::indexed(Gp::R15, Gp::R10, 1, 8), Gp::Rcx);
    a.mov_rr(true, Gp::Rax, Gp::R8);

    a.bind(lbl_ok);
    a.ret();
    a.bind(lbl_fail);
    a.mov_ri64(Gp::Rax, u64::MAX);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Multi-memory `memory.copy(Rdi = dst, Rsi = src, Rdx = len, Rcx = dst_desc_off, R8 = src_desc_off) -> R11d = 0 | TRAP_OOB`.
pub(super) fn emit_helper_extra_mem_copy(spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(160);
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();
    let lbl_bwd = a.new_label();
    // Bounds check dst: dst + len <= dst_len
    a.mov_rr(true, Gp::Rax, Gp::Rdi);
    a.add_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rm(true, Gp::Rax, Mem::indexed(Gp::R15, Gp::Rcx, 1, 8));
    a.jcc(Cond::A, lbl_oob);
    // Bounds check src: src + len <= src_len
    a.mov_rr(true, Gp::Rax, Gp::Rsi);
    a.add_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rm(true, Gp::Rax, Mem::indexed(Gp::R15, Gp::R8, 1, 8));
    a.jcc(Cond::A, lbl_oob);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);
    if spectre {
        a.lfence();
    }
    a.add_rm(true, Gp::Rdi, Mem::indexed(Gp::R15, Gp::Rcx, 1, 0));
    a.add_rm(true, Gp::Rsi, Mem::indexed(Gp::R15, Gp::R8, 1, 0));
    a.mov_rr(true, Gp::Rcx, Gp::Rdx);
    let forward = a.new_label();
    a.mov_rr(true, Gp::Rax, Gp::Rdi);
    a.sub_rr(true, Gp::Rax, Gp::Rsi);
    a.jcc(Cond::Be, forward); // dst <= src
    a.cmp_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::B, lbl_bwd); // 0 < dst - src < len
    a.bind(forward);
    a.rep_movsb();
    a.jmp(lbl_ok);
    a.bind(lbl_bwd);
    if spectre {
        a.lfence();
    }
    a.sub_ri(true, Gp::Rcx, 1);
    a.movzx_rm8(false, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::Rcx, 1, 0));
    a.mov_mr8(Mem::indexed(Gp::Rdi, Gp::Rcx, 1, 0), Gp::Rax);
    a.test_rr(true, Gp::Rcx, Gp::Rcx);
    a.jcc(Cond::Ne, lbl_bwd);
    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();
    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_OOB));
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Multi-memory `memory.fill(Rdi = dst, Rsi = val, Rdx = len, Rcx = desc_off) -> R11d = 0 | TRAP_OOB`.
pub(super) fn emit_helper_extra_mem_fill(spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(96);
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();
    a.mov_rr(true, Gp::Rax, Gp::Rdi);
    a.add_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rm(true, Gp::Rax, Mem::indexed(Gp::R15, Gp::Rcx, 1, 8));
    a.jcc(Cond::A, lbl_oob);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);
    if spectre {
        a.lfence();
    }
    a.add_rm(true, Gp::Rdi, Mem::indexed(Gp::R15, Gp::Rcx, 1, 0));
    a.mov_rr(false, Gp::Rax, Gp::Rsi);
    a.mov_rr(true, Gp::Rcx, Gp::Rdx);
    a.rep_stosb();
    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();
    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_OOB));
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

#[cfg(test)]
#[test]
fn extra_mem_copy_uses_bulk_forward_for_disjoint_high_destinations() {
    // Decode the two relaxed short jumps guarding REP MOVSB. Functional copies
    // alone cannot distinguish the slow backwards loop on disjoint addresses.
    for hardened in [false, true] {
        let bytes = emit_helper_extra_mem_copy(hardened).unwrap().code;
        let bulk = bytes.windows(2).position(|w| w == [0xf3, 0xa4]).unwrap();
        let mut sub = Asm::new();
        sub.sub_rr(true, Gp::Rax, Gp::Rsi);
        let mut cmp = Asm::new();
        cmp.cmp_rr(true, Gp::Rax, Gp::Rdx);
        let jb = bulk - 2;
        assert_eq!(&bytes[jb - cmp.code.len()..jb], cmp.code);
        assert_eq!(bytes[jb], 0x72); // JB: unsigned distance < count
        let backwards = (bulk as isize + bytes[jb + 1] as i8 as isize) as usize;
        assert!(backwards > bulk + 2 && backwards < bytes.len());
        let jbe = jb - cmp.code.len() - 2;
        assert_eq!(&bytes[jbe - sub.code.len()..jbe], sub.code);
        assert_eq!(bytes[jbe], 0x76); // JBE: low or equal addresses go forward
        assert_eq!(jbe + 2 + bytes[jbe + 1] as usize, bulk);
    }
}

/// Bulk `memory.init(Rdi = dst, Rsi = src, Rdx = len, Rcx = data_idx, R8 = mem_desc_off) -> R11d`.
pub(super) fn emit_helper_mem_init(
    passive_table_off: u32,
    drop_off: i32,
    spectre: bool,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(128);
    let lbl_not_dropped = a.new_label();
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();

    a.lea_rip(Gp::R9, RelocTarget::Rodata(passive_table_off));
    a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R9, Gp::Rcx, 8, 4)); // seg_len
    a.movzx_rm8(false, Gp::R10, Mem::indexed(Gp::R15, Gp::Rcx, 1, drop_off));
    a.test_rr(false, Gp::R10, Gp::R10);
    a.jcc(Cond::E, lbl_not_dropped);
    a.xor_rr(false, Gp::Rax, Gp::Rax);
    a.bind(lbl_not_dropped);

    // Check `src + len <= seg_len` (no u64 wrap).
    a.mov_rr(true, Gp::R10, Gp::Rsi);
    a.add_rr(true, Gp::R10, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rr(true, Gp::R10, Gp::Rax);
    a.jcc(Cond::A, lbl_oob);

    // Check `dst + len <= mem_len` (no u64 wrap).
    a.mov_rr(true, Gp::R10, Gp::Rdi);
    a.add_rr(true, Gp::R10, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rm(true, Gp::R10, Mem::indexed(Gp::R15, Gp::R8, 1, 8));
    a.jcc(Cond::A, lbl_oob);

    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);
    if spectre {
        a.lfence();
    }

    a.movsxd_rm(Gp::R10, Mem::indexed(Gp::R9, Gp::Rcx, 8, 0));
    a.add_rr(true, Gp::R9, Gp::R10);
    a.add_rr(true, Gp::Rsi, Gp::R9);
    a.add_rm(true, Gp::Rdi, Mem::indexed(Gp::R15, Gp::R8, 1, 0));
    a.mov_rr(true, Gp::Rcx, Gp::Rdx);
    a.rep_movsb();

    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();
    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_OOB));
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Bulk `table.init(Rdi = dst, Rsi = src, Rdx = len, Rcx = elem_idx, R8 = tbl_desc_off) -> R11d`.
pub(super) fn emit_helper_table_init(
    elem_table_off: u32,
    drop_off: i32,
    gc: Option<&gc_rt::GcCtxLayout>,
    spectre: bool,
) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(192);
    let lbl_not_dropped = a.new_label();
    let lbl_loop = a.new_label();
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();

    if let Some(gc_lay) = gc {
        let lbl_dynamic = a.new_label();
        let lbl_lp_dyn = a.new_label();
        a.lea_rip(Gp::R9, RelocTarget::Rodata(gc_lay.gc_elem_desc_ro_off));
        a.mov_rr(true, Gp::R11, Gp::Rcx);
        a.shl_imm(true, Gp::R11, 4); // elem_idx * 16
        a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R9, Gp::R11, 1, 4)); // elem_len
        a.movzx_rm8(false, Gp::R10, Mem::indexed(Gp::R15, Gp::Rcx, 1, drop_off));
        a.test_rr(false, Gp::R10, Gp::R10);
        a.jcc(Cond::E, lbl_not_dropped);
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.bind(lbl_not_dropped);

        a.mov_rr(true, Gp::R10, Gp::Rsi);
        a.add_rr(true, Gp::R10, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::R10, Gp::Rax);
        a.jcc(Cond::A, lbl_oob);

        a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R15, Gp::R8, 1, 8));
        a.mov_rr(true, Gp::R10, Gp::Rdi);
        a.add_rr(true, Gp::R10, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::R10, Gp::Rax);
        a.jcc(Cond::A, lbl_oob);

        a.test_rr(true, Gp::Rdx, Gp::Rdx);
        a.jcc(Cond::E, lbl_ok);
        if spectre {
            a.lfence();
        }

        a.mov_rm(true, Gp::Rax, Mem::indexed(Gp::R15, Gp::R8, 1, 0)); // tbl_u64_base
        a.lea(true, Gp::Rax, Mem::indexed(Gp::Rax, Gp::Rdi, 8, 0));
        a.movsxd_rm(Gp::R10, Mem::indexed(Gp::R9, Gp::R11, 1, 8)); // gc_buf_byte_off
        a.test_rr(true, Gp::R10, Gp::R10);
        a.jcc(Cond::Ge, lbl_dynamic);

        // Static `u32` entries in `.rodata`
        a.movsxd_rm(Gp::R10, Mem::indexed(Gp::R9, Gp::R11, 1, 0));
        a.add_rr(true, Gp::R9, Gp::R10);
        a.lea(true, Gp::R9, Mem::indexed(Gp::R9, Gp::Rsi, 4, 0));
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.bind(lbl_loop);
        if spectre {
            a.lfence();
        }
        a.mov_rm(false, Gp::R10, Mem::indexed(Gp::R9, Gp::Rcx, 4, 0));
        a.mov_mr(true, Mem::indexed(Gp::Rax, Gp::Rcx, 8, 0), Gp::R10);
        a.add_ri(true, Gp::Rcx, 1);
        a.cmp_rr(true, Gp::Rcx, Gp::Rdx);
        a.jcc(Cond::B, lbl_loop);
        a.jmp(lbl_ok);

        // Dynamic `u64` entries in `Ctx.gc_elem_buf_ptr`
        a.bind(lbl_dynamic);
        a.add_rm(
            true,
            Gp::R10,
            Mem::base_disp(Gp::R15, gc_lay.gc_state_off + gc_rt::GC_OFF_ELEM_BUF_PTR),
        );
        a.lea(true, Gp::R9, Mem::indexed(Gp::R10, Gp::Rsi, 8, 0));
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.bind(lbl_lp_dyn);
        if spectre {
            a.lfence();
        }
        a.mov_rm(true, Gp::R10, Mem::indexed(Gp::R9, Gp::Rcx, 8, 0));
        a.mov_mr(true, Mem::indexed(Gp::Rax, Gp::Rcx, 8, 0), Gp::R10);
        a.add_ri(true, Gp::Rcx, 1);
        a.cmp_rr(true, Gp::Rcx, Gp::Rdx);
        a.jcc(Cond::B, lbl_lp_dyn);
    } else {
        a.lea_rip(Gp::R9, RelocTarget::Rodata(elem_table_off));
        a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R9, Gp::Rcx, 8, 4)); // elem_len
        a.movzx_rm8(false, Gp::R10, Mem::indexed(Gp::R15, Gp::Rcx, 1, drop_off));
        a.test_rr(false, Gp::R10, Gp::R10);
        a.jcc(Cond::E, lbl_not_dropped);
        a.xor_rr(false, Gp::Rax, Gp::Rax);
        a.bind(lbl_not_dropped);

        // Check `src + len <= elem_len`.
        a.mov_rr(true, Gp::R10, Gp::Rsi);
        a.add_rr(true, Gp::R10, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::R10, Gp::Rax);
        a.jcc(Cond::A, lbl_oob);

        // Check `dst + len <= tbl_cur_len`.
        a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R15, Gp::R8, 1, 8));
        a.mov_rr(true, Gp::R10, Gp::Rdi);
        a.add_rr(true, Gp::R10, Gp::Rdx);
        a.jcc(Cond::B, lbl_oob);
        a.cmp_rr(true, Gp::R10, Gp::Rax);
        a.jcc(Cond::A, lbl_oob);

        a.test_rr(true, Gp::Rdx, Gp::Rdx);
        a.jcc(Cond::E, lbl_ok);
        if spectre {
            a.lfence();
        }

        a.movsxd_rm(Gp::R10, Mem::indexed(Gp::R9, Gp::Rcx, 8, 0));
        a.add_rr(true, Gp::R9, Gp::R10); // seg_u32_base
        a.lea(true, Gp::R9, Mem::indexed(Gp::R9, Gp::Rsi, 4, 0));
        a.mov_rm(true, Gp::Rax, Mem::indexed(Gp::R15, Gp::R8, 1, 0)); // tbl_u64_base
        a.lea(true, Gp::Rax, Mem::indexed(Gp::Rax, Gp::Rdi, 8, 0));
        a.xor_rr(false, Gp::Rcx, Gp::Rcx);
        a.bind(lbl_loop);
        if spectre {
            a.lfence();
        }
        a.mov_rm(false, Gp::R10, Mem::indexed(Gp::R9, Gp::Rcx, 4, 0));
        a.mov_mr(true, Mem::indexed(Gp::Rax, Gp::Rcx, 8, 0), Gp::R10);
        a.add_ri(true, Gp::Rcx, 1);
        a.cmp_rr(true, Gp::Rcx, Gp::Rdx);
        a.jcc(Cond::B, lbl_loop);
    }

    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();
    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_TABLE_OOB));
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Bulk `table.copy(Rdi = dst, Rsi = src, Rdx = len, Rcx = dst_desc_off, R8 = src_desc_off) -> R11d`.
pub(super) fn emit_helper_table_copy(spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(144);
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();
    let lbl_bwd = a.new_label();
    let lbl_fwd = a.new_label();

    a.mov_rm(false, Gp::R9, Mem::indexed(Gp::R15, Gp::Rcx, 1, 8));
    a.mov_rr(true, Gp::Rax, Gp::Rdi);
    a.add_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rr(true, Gp::Rax, Gp::R9);
    a.jcc(Cond::A, lbl_oob);

    a.mov_rm(false, Gp::R9, Mem::indexed(Gp::R15, Gp::R8, 1, 8));
    a.mov_rr(true, Gp::Rax, Gp::Rsi);
    a.add_rr(true, Gp::Rax, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rr(true, Gp::Rax, Gp::R9);
    a.jcc(Cond::A, lbl_oob);

    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);
    if spectre {
        a.lfence();
    }

    a.mov_rm(true, Gp::R9, Mem::indexed(Gp::R15, Gp::Rcx, 1, 0));
    a.lea(true, Gp::Rdi, Mem::indexed(Gp::R9, Gp::Rdi, 8, 0));
    a.mov_rm(true, Gp::R9, Mem::indexed(Gp::R15, Gp::R8, 1, 0));
    a.lea(true, Gp::Rsi, Mem::indexed(Gp::R9, Gp::Rsi, 8, 0));

    a.cmp_rr(true, Gp::Rdi, Gp::Rsi);
    a.jcc(Cond::A, lbl_bwd);
    a.xor_rr(false, Gp::Rcx, Gp::Rcx);
    a.bind(lbl_fwd);
    if spectre {
        a.lfence();
    }
    a.mov_rm(true, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::Rcx, 8, 0));
    a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::Rcx, 8, 0), Gp::Rax);
    a.add_ri(true, Gp::Rcx, 1);
    a.cmp_rr(true, Gp::Rcx, Gp::Rdx);
    a.jcc(Cond::B, lbl_fwd);
    a.jmp(lbl_ok);

    a.bind(lbl_bwd);
    if spectre {
        a.lfence();
    }
    a.sub_ri(true, Gp::Rdx, 1);
    a.mov_rm(true, Gp::Rax, Mem::indexed(Gp::Rsi, Gp::Rdx, 8, 0));
    a.mov_mr(true, Mem::indexed(Gp::Rdi, Gp::Rdx, 8, 0), Gp::Rax);
    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::Ne, lbl_bwd);

    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();
    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_TABLE_OOB));
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Bulk `table.grow(Rdi = init_val, Rsi = delta, Rdx = tbl_desc_off) -> Rax (old_len | 0xffff_ffff)`.
pub(super) fn emit_helper_table_grow(spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(96);
    let lbl_fail = a.new_label();
    let lbl_done = a.new_label();
    let lbl_loop = a.new_label();

    a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R15, Gp::Rdx, 1, 8)); // old_len
    a.mov_rm(false, Gp::Rcx, Mem::indexed(Gp::R15, Gp::Rdx, 1, 12)); // max_len
    a.mov_rr(true, Gp::R8, Gp::Rax);
    a.add_rr(true, Gp::R8, Gp::Rsi);
    a.jcc(Cond::B, lbl_fail);
    a.cmp_rr(true, Gp::R8, Gp::Rcx);
    a.jcc(Cond::A, lbl_fail);

    a.test_rr(true, Gp::Rsi, Gp::Rsi);
    a.jcc(Cond::E, lbl_done);
    if spectre {
        a.lfence();
    }

    a.mov_rm(true, Gp::R9, Mem::indexed(Gp::R15, Gp::Rdx, 1, 0)); // tbl_ptr
    a.mov_rr(true, Gp::Rcx, Gp::Rax);
    a.bind(lbl_loop);
    if spectre {
        a.lfence();
    }
    a.mov_mr(true, Mem::indexed(Gp::R9, Gp::Rcx, 8, 0), Gp::Rdi);
    a.add_ri(true, Gp::Rcx, 1);
    a.cmp_rr(true, Gp::Rcx, Gp::R8);
    a.jcc(Cond::B, lbl_loop);
    a.mov_mr(false, Mem::indexed(Gp::R15, Gp::Rdx, 1, 8), Gp::R8);

    a.bind(lbl_done);
    a.ret();
    a.bind(lbl_fail);
    a.mov_ri64(Gp::Rax, u64::MAX);
    a.ret();
    a.finish_labels()?;
    Ok(a)
}

/// Bulk `table.fill(Rdi = dst, Rsi = val, Rdx = len, Rcx = tbl_desc_off) -> R11d`.
pub(super) fn emit_helper_table_fill(spectre: bool) -> Result<Asm, String> {
    let mut a = Asm::with_capacity(96);
    let lbl_oob = a.new_label();
    let lbl_ok = a.new_label();
    let lbl_loop = a.new_label();

    a.mov_rm(false, Gp::Rax, Mem::indexed(Gp::R15, Gp::Rcx, 1, 8)); // cur_len
    a.mov_rr(true, Gp::R8, Gp::Rdi);
    a.add_rr(true, Gp::R8, Gp::Rdx);
    a.jcc(Cond::B, lbl_oob);
    a.cmp_rr(true, Gp::R8, Gp::Rax);
    a.jcc(Cond::A, lbl_oob);

    a.test_rr(true, Gp::Rdx, Gp::Rdx);
    a.jcc(Cond::E, lbl_ok);
    if spectre {
        a.lfence();
    }

    a.mov_rm(true, Gp::R9, Mem::indexed(Gp::R15, Gp::Rcx, 1, 0));
    a.lea(true, Gp::R9, Mem::indexed(Gp::R9, Gp::Rdi, 8, 0));
    a.xor_rr(false, Gp::R8, Gp::R8);
    a.bind(lbl_loop);
    if spectre {
        a.lfence();
    }
    a.mov_mr(true, Mem::indexed(Gp::R9, Gp::R8, 8, 0), Gp::Rsi);
    a.add_ri(true, Gp::R8, 1);
    a.cmp_rr(true, Gp::R8, Gp::Rdx);
    a.jcc(Cond::B, lbl_loop);

    a.bind(lbl_ok);
    a.xor_rr(false, Gp::R11, Gp::R11);
    a.ret();
    a.bind(lbl_oob);
    a.mov_ri32(Gp::R11, u32::from(TRAP_TABLE_OOB));
    a.ret();
    a.finish_labels()?;
    Ok(a)
}
