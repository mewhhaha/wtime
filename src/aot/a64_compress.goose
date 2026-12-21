namespace waot;

import std;
import binary;
import aot.elf;
import aot.a64_asm;
import aot.x64_compress;

// Reversible ARM64 BCJ filter: converts 26-bit PC-relative word offsets in
// B (0x14..0x17) and BL (0x94..0x97) instructions into absolute word targets.
fn a64_bcj_encode(code: u8[>..]&) {
    let nwords = code.len >> 2;
    for i in 0..nwords {
        let off = i << 2;
        let w = binary::u32le(code, off);
        if (w & 0x7C000000) == 0x14000000 {
            let target = (w + (i as u32)) & 0x03FFFFFF;
            let nw = (w & 0xFC000000) | target;
            code[off] = nw as! u8;
            code[off + 1] = (nw >> 8) as! u8;
            code[off + 2] = (nw >> 16) as! u8;
            code[off + 3] = (nw >> 24) as! u8;
        }
    }
}

fn a64c_lsr_imm(a: A64Asm&, rd: u32, rn: u32, imm: u32) {
    a64_emit(a, 0x53007C00 | ((imm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
}

fn a64c_lsl_imm(a: A64Asm&, rd: u32, rn: u32, imm: u32) {
    let immr = (32 - imm) & 31;
    let imms = (31 - imm) & 31;
    a64_emit(a, 0x53000000 | (immr << 16) | (imms << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64c_add_lsr(a: A64Asm&, rd: u32, rn: u32, rm: u32, imm: u32) {
    a64_emit(a, 0x0B400000 | ((rm & 31) << 16) | ((imm & 31) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64c_sub_lsr(a: A64Asm&, rd: u32, rn: u32, rm: u32, imm: u32) {
    a64_emit(a, 0x4B400000 | ((rm & 31) << 16) | ((imm & 31) << 10) | ((rn & 31) << 5) | (rd & 31));
}

fn a64c_ldrh_idx(a: A64Asm&, rt: u32, rn: u32, rm: u32) {
    // LDRH Wt, [Xn, Xm, LSL #1]
    a64_emit(a, 0x78607800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
}

fn a64c_strh_idx(a: A64Asm&, rt: u32, rn: u32, rm: u32) {
    // STRH Wt, [Xn, Xm, LSL #1]
    a64_emit(a, 0x78207800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
}

fn a64c_ldrb_post(a: A64Asm&, rt: u32, rn: u32) {
    // LDRB Wt, [Xn], #1
    a64_emit(a, 0x38401400 | ((rn & 31) << 5) | (rt & 31));
}

fn a64c_strb_post(a: A64Asm&, rt: u32, rn: u32) {
    // STRB Wt, [Xn], #1
    a64_emit(a, 0x38001400 | ((rn & 31) << 5) | (rt & 31));
}

fn a64c_br(a: A64Asm&, rn: u32) {
    a64_emit(a, 0xD61F0000 | ((rn & 31) << 5));
}

fn a64c_cmp_w(a: A64Asm&, lhs: u32, rhs: u32, cond: u8, target: i64) {
    a64_subs_rr(a, false, 31, lhs, rhs);
    a64_bcond(a, cond, target);
}

fn a64c_cmp_wi(a: A64Asm&, lhs: u32, imm: u32, cond: u8, target: i64) {
    // SUBS WZR, Wn, #imm12
    a64_emit(a, 0x7100001F | ((imm & 0xFFF) << 10) | ((lhs & 31) << 5));
    a64_bcond(a, cond, target);
}

// Emit a self-decompressing standalone Linux AArch64 ET_EXEC with a single RX PT_LOAD.
// Uses pure-AArch64 LZMA1 (lc=1, lp=2, pb=2) decoder + ARM64 un-BCJ + strict W^X mprotect
// + I-cache/D-cache maintenance + 2-insn self-unmapping trampoline (0 residual RSS).
fn a64_emit_compressed_elf64(
    code_in: const u8[:],
    rodata: const u8[:],
    entry_code_off: u64,
    code_vaddr: u64,
    ro_vaddr: u64,
    out: u8[>..]&,
    high_ratio: bool = false,
) -> bool {
    let code_len: u64 = code_in.len as u64;
    let ro_len: u64 = rodata.len as u64;
    let uncomp_len: u64 = code_len + ro_len;
    let ro_end_pg = align_up(if ro_len > 0 { ro_vaddr + ro_len } else { ro_vaddr }, 65536);
    let map_len = ro_end_pg - code_vaddr;
    let stub_vaddr = align_up(ro_end_pg + 65536, 65536);
    let entry_vaddr = code_vaddr + entry_code_off;
    let tramp_vaddr = code_vaddr + code_len;

    // 1. Apply reversible ARM64 BCJ filter to code and LZMA1(lc=1,lp=2,pb=2)-compress [BCJ(code) || rodata].
    var payload: u8[>..] = [];
    payload.append(code_in);
    a64_bcj_encode(payload);
    if ro_len > 0 { payload.append(rodata); }
    var comp: u8[>..] = [];
    x64_lzma_encode(payload, comp, high_ratio, true);

    // 2. Assemble the pure AArch64 LZMA1 (lc=1, lp=2, pb=2) decompressor stub.
    // Register map:
    //   W8  = pos_state (pos & 3)
    //   X9  = dst_start (code_vaddr, 4-byte aligned)
    //   X19 = src compressed ptr
    //   X20 = dst output ptr
    //   X21 = dst_end (code_vaddr + uncomp_len)
    //   W22 = range, W23 = code
    //   X24 = probs[7319] base (SP)
    //   X25 = saved Linux SP
    //   W26 = state (0..11)
    //   W27 = rep0, W28 = rep1, W15 = rep2, W14 = rep3
    //   X17 = saved LR for dec_tree / dec_rev
    //   X16 = saved LR for dec_len
    var s = A64Asm {};
    let l_start = a64_new_label(s);
    let l_fail = a64_new_label(s);
    let l_dec_bit = a64_new_label(s);
    let l_dec_tree = a64_new_label(s);
    let l_dec_rev = a64_new_label(s);
    let l_dec_len = a64_new_label(s);
    let l_payload_lo = a64_new_label(s);

    a64_b(s, l_start);

    // --- Helper: dec_bit(X0 = prob idx) -> W0 = bit (0/1), clobbers W1..W3 ---
    a64_bind(s, l_dec_bit);
    {
        let l_bit1 = a64_new_label(s);
        let l_norm = a64_new_label(s);
        let l_done = a64_new_label(s);
        a64c_ldrh_idx(s, 1, 24, 0);          // w1 = probs[x0]
        a64c_lsr_imm(s, 2, 22, 11);          // w2 = range >> 11
        a64_mul(s, false, 2, 2, 1);          // w2 = bound
        a64c_cmp_w(s, 23, 2, 2, l_bit1);     // if code >=u bound goto bit1
        // bit 0:
        a64_mov_rr(s, false, 22, 2);         // range = bound
        a64_movz(s, false, 3, 2048, 0);
        a64_sub_rr(s, false, 3, 3, 1);       // w3 = 2048 - p
        a64c_add_lsr(s, 1, 1, 3, 5);         // p += (2048 - p) >> 5
        a64c_strh_idx(s, 1, 24, 0);
        a64_movz(s, false, 0, 0, 0);
        a64_b(s, l_norm);
        // bit 1:
        a64_bind(s, l_bit1);
        a64_sub_rr(s, false, 22, 22, 2);     // range -= bound
        a64_sub_rr(s, false, 23, 23, 2);     // code -= bound
        a64c_sub_lsr(s, 1, 1, 1, 5);         // p -= p >> 5
        a64c_strh_idx(s, 1, 24, 0);
        a64_movz(s, false, 0, 1, 0);
        // normalize:
        a64_bind(s, l_norm);
        a64c_lsr_imm(s, 2, 22, 24);
        a64c_cmp_wi(s, 2, 0, 1, l_done);     // if (range >> 24) != 0 ret
        a64c_lsl_imm(s, 22, 22, 8);
        a64c_lsl_imm(s, 23, 23, 8);
        a64c_ldrb_post(s, 2, 19);
        a64_orr(s, false, 23, 23, 2);
        a64_bind(s, l_done);
        a64_ret(s);
    }

    // --- Helper: dec_tree(X4 = base, W5 = nbits) -> W6 = symbol, clobbers X0..X3, W5, W7, X17 ---
    a64_bind(s, l_dec_tree);
    {
        let l_lp = a64_new_label(s);
        a64_mov_rr(s, true, 17, 30);
        a64_movz(s, false, 6, 1, 0);         // m = 1
        a64_movz(s, false, 7, 1, 0);
        a64_lslv(s, false, 7, 7, 5);         // limit = 1 << nbits
        a64_bind(s, l_lp);
        a64_add_rr(s, true, 0, 4, 6);        // x0 = base + m
        a64_bl(s, l_dec_bit);
        a64c_lsl_imm(s, 6, 6, 1);
        a64_orr(s, false, 6, 6, 0);
        a64_sub_imm(s, false, 5, 5, 1);
        a64c_cmp_wi(s, 5, 0, 1, l_lp);
        a64_sub_rr(s, false, 6, 6, 7);       // m - (1 << nbits)
        a64_mov_rr(s, true, 30, 17);
        a64_ret(s);
    }

    // --- Helper: dec_rev(X4 = base, W5 = nbits) -> W6 = rev symbol, clobbers X0..X3, W5, W7, W10, X17 ---
    a64_bind(s, l_dec_rev);
    {
        let l_lp = a64_new_label(s);
        a64_mov_rr(s, true, 17, 30);
        a64_movz(s, false, 6, 0, 0);         // sym = 0
        a64_movz(s, false, 7, 1, 0);         // m = 1
        a64_movz(s, false, 10, 0, 0);        // shift = 0
        a64_bind(s, l_lp);
        a64_add_rr(s, true, 0, 4, 7);
        a64_bl(s, l_dec_bit);
        a64c_lsl_imm(s, 7, 7, 1);
        a64_orr(s, false, 7, 7, 0);
        a64_lslv(s, false, 0, 0, 10);
        a64_orr(s, false, 6, 6, 0);
        a64_add_imm(s, false, 10, 10, 1);
        a64_sub_imm(s, false, 5, 5, 1);
        a64c_cmp_wi(s, 5, 0, 1, l_lp);
        a64_mov_rr(s, true, 30, 17);
        a64_ret(s);
    }

    // --- Helper: dec_len(X11 = coder base, W8 = pos_state 0..3) -> W6 = length (2..273) ---
    a64_bind(s, l_dec_len);
    {
        let l_mid = a64_new_label(s);
        let l_hi = a64_new_label(s);
        let l_ret = a64_new_label(s);
        a64_mov_rr(s, true, 16, 30);
        a64_mov_rr(s, true, 0, 11);
        a64_bl(s, l_dec_bit);
        a64c_cmp_wi(s, 0, 0, 1, l_mid);
        a64c_lsl_imm(s, 4, 8, 3);
        a64_add_rr(s, true, 4, 11, 4);
        a64_add_imm(s, true, 4, 4, 2);
        a64_movz(s, false, 5, 3, 0);
        a64_bl(s, l_dec_tree);
        a64_add_imm(s, false, 6, 6, 2);
        a64_b(s, l_ret);
        a64_bind(s, l_mid);
        a64_add_imm(s, true, 0, 11, 1);
        a64_bl(s, l_dec_bit);
        a64c_cmp_wi(s, 0, 0, 1, l_hi);
        a64c_lsl_imm(s, 4, 8, 3);
        a64_add_rr(s, true, 4, 11, 4);
        a64_add_imm(s, true, 4, 4, 34);
        a64_movz(s, false, 5, 3, 0);
        a64_bl(s, l_dec_tree);
        a64_add_imm(s, false, 6, 6, 10);
        a64_b(s, l_ret);
        a64_bind(s, l_hi);
        a64_add_imm(s, true, 4, 11, 66);
        a64_movz(s, false, 5, 8, 0);
        a64_bl(s, l_dec_tree);
        a64_add_imm(s, false, 6, 6, 18);
        a64_bind(s, l_ret);
        a64_mov_rr(s, true, 30, 16);
        a64_ret(s);
    }

    // --- Failure exit ---
    a64_bind(s, l_fail);
    a64_movz(s, true, 0, 126, 0);
    a64_syscall(s, 94);
    a64_brk(s);

    // --- Entry point ---
    a64_bind(s, l_start);
    a64_get_sp(s, 25); // Save original Linux SP

    // mmap(code_vaddr, map_len, PROT_READ|PROT_WRITE=3, MAP_PRIVATE|MAP_ANON|MAP_FIXED=0x32, -1, 0)
    a64_mov_imm64(s, 0, code_vaddr);
    a64_mov_imm64(s, 1, map_len);
    a64_movz(s, true, 2, 3, 0);
    a64_movz(s, true, 3, 0x32, 0);
    a64_mov_imm64(s, 4, 0xFFFFFFFFFFFFFFFF);
    a64_movz(s, true, 5, 0, 0);
    a64_syscall(s, 222);
    a64_mov_imm64(s, 1, code_vaddr);
    a64_cmp(s, 0, 1, 1, l_fail);

    // Allocate 14,656 B stack frame for probs[7319] and initialize all entries to 1024.
    a64_frame(s, 14656, true);
    a64_get_sp(s, 24);
    {
        let l_init = a64_new_label(s);
        a64_movz(s, false, 0, 0, 0);
        a64_movz(s, false, 1, 1024, 0);
        a64_movz(s, false, 2, LZ2_PROBS_TOTAL as u32, 0);
        a64_bind(s, l_init);
        a64c_strh_idx(s, 1, 24, 0);
        a64_add_imm(s, false, 0, 0, 1);
        a64c_cmp_w(s, 0, 2, 3, l_init);
    }

    // Reserve 4-word mov_imm64 slot for X19 = payload_vaddr (patched once stub size is known).
    a64_bind(s, l_payload_lo);
    a64_movz(s, true, 19, 0, 0);
    a64_movk(s, true, 19, 0, 1);
    a64_movk(s, true, 19, 0, 2);
    a64_movk(s, true, 19, 0, 3);

    a64_mov_imm64(s, 9, code_vaddr);
    a64_mov_rr(s, true, 20, 9);
    a64_mov_imm64(s, 21, code_vaddr + uncomp_len);
    a64_mov_imm64(s, 22, 0xFFFFFFFF);
    a64_movz(s, false, 23, 0, 0);
    a64_movz(s, false, 26, 0, 0); // state
    a64_movz(s, false, 27, 0, 0); // rep0
    a64_movz(s, false, 28, 0, 0); // rep1
    a64_movz(s, false, 15, 0, 0); // rep2
    a64_movz(s, false, 14, 0, 0); // rep3

    // Read 5 initial range-coder bytes into W23.
    for _ in 0..5 {
        a64c_lsl_imm(s, 23, 23, 8);
        a64c_ldrb_post(s, 2, 19);
        a64_orr(s, false, 23, 23, 2);
    }

    // --- Main LZMA1 decode loop ---
    let l_main = a64_new_label(s);
    let l_after_lz = a64_new_label(s);
    let l_match = a64_new_label(s);
    let l_rep = a64_new_label(s);
    let l_copy = a64_new_label(s);

    a64_bind(s, l_main);
    a64_cmp(s, 20, 21, 2, l_after_lz); // if dst >= dst_end done

    // W8 = pos_state = (dst - dst_start) & 3 (code_vaddr is 64 KiB aligned -> dst & 3)
    a64_movz(s, false, 8, 3, 0);
    a64_and(s, false, 8, 20, 8);

    // is_match = dec_bit(LZ2_IS_MATCH + (state << 2) + pos_state)
    a64c_lsl_imm(s, 0, 26, 2);
    a64_orr(s, false, 0, 0, 8);
    a64_bl(s, l_dec_bit);
    a64c_cmp_wi(s, 0, 0, 1, l_match);

    // === Literal ===
    {
        let l_prev0 = a64_new_label(s);
        let l_lit_norm = a64_new_label(s);
        let l_lit_m_lp = a64_new_label(s);
        let l_lit_n_lp = a64_new_label(s);
        let l_lit_done = a64_new_label(s);
        let l_st_sub3 = a64_new_label(s);
        let l_st_sub6 = a64_new_label(s);
        let l_st_done = a64_new_label(s);

        // prev_b = (dst > dst_start) ? dst[-1] : 0
        a64_movz(s, false, 4, 0, 0);
        a64_cmp(s, 20, 9, 9, l_prev0); // ls => dst <= dst_start
        a64_emit(s, 0x385FF000 | (20 << 5) | 4); // ldurb w4, [x20, #-1]
        a64_bind(s, l_prev0);
        // lit_base (X12) = LZ2_LITERAL + (((pos & 3) << 1) | (prev_b >> 7)) * 768
        a64c_lsr_imm(s, 4, 4, 7);
        a64c_lsl_imm(s, 5, 8, 1);
        a64_orr(s, false, 4, 4, 5);
        a64_movz(s, false, 5, 768, 0);
        a64_mul(s, false, 4, 4, 5);
        a64_movz(s, true, 12, LZ2_LITERAL as u32, 0);
        a64_add_rr(s, true, 12, 12, 4);

        a64_movz(s, false, 6, 1, 0); // sym = 1
        a64c_cmp_wi(s, 26, 7, 3, l_lit_norm); // if state < 7 normal literal

        // Matched literal: mb (W13) = dst[-(rep0 + 1)]
        a64_add_imm(s, true, 4, 27, 1);
        a64_sub_rr(s, true, 4, 20, 4);
        a64_emit(s, 0x39400000 | (4 << 5) | 13); // ldrb w13, [x4]
        a64_bind(s, l_lit_m_lp);
        a64c_lsr_imm(s, 10, 13, 7);          // mbit = (mb >> 7) & 1
        a64_and(s, false, 10, 10, 10);       // keep 0/1
        a64_movz(s, false, 5, 1, 0);
        a64_and(s, false, 10, 10, 5);
        a64c_lsl_imm(s, 13, 13, 1);          // mb <<= 1
        a64_add_imm(s, false, 5, 10, 1);     // 1 + mbit
        a64c_lsl_imm(s, 5, 5, 8);            // (1 + mbit) << 8
        a64_add_rr(s, true, 0, 12, 5);
        a64_add_rr(s, true, 0, 0, 6);        // lit_base + ((1+mbit)<<8) + sym
        a64_bl(s, l_dec_bit);
        a64c_lsl_imm(s, 6, 6, 1);
        a64_orr(s, false, 6, 6, 0);
        a64c_cmp_wi(s, 6, 256, 2, l_lit_done); // if sym >= 256 done
        a64c_cmp_w(s, 0, 10, 0, l_lit_m_lp); // if bit == mbit continue matched loop
        // Fall through to normal literal loop for remaining bits!

        a64_bind(s, l_lit_norm);
        a64_bind(s, l_lit_n_lp);
        a64_add_rr(s, true, 0, 12, 6);
        a64_bl(s, l_dec_bit);
        a64c_lsl_imm(s, 6, 6, 1);
        a64_orr(s, false, 6, 6, 0);
        a64c_cmp_wi(s, 6, 256, 3, l_lit_n_lp);

        a64_bind(s, l_lit_done);
        a64c_strb_post(s, 6, 20);
        // Update state: <4 -> 0; <10 -> state - 3; else state - 6
        a64c_cmp_wi(s, 26, 4, 2, l_st_sub3);
        a64_movz(s, false, 26, 0, 0);
        a64_b(s, l_st_done);
        a64_bind(s, l_st_sub3);
        a64c_cmp_wi(s, 26, 10, 2, l_st_sub6);
        a64_sub_imm(s, false, 26, 26, 3);
        a64_b(s, l_st_done);
        a64_bind(s, l_st_sub6);
        a64_sub_imm(s, false, 26, 26, 6);
        a64_bind(s, l_st_done);
        a64_b(s, l_main);
    }

    // === Match or Rep ===
    a64_bind(s, l_match);
    a64_add_imm(s, true, 0, 26, LZ2_IS_REP as u32);
    a64_bl(s, l_dec_bit);
    a64c_cmp_wi(s, 0, 0, 1, l_rep);

    // === Normal match ===
    {
        let l_slot_small = a64_new_label(s);
        let l_slot_big = a64_new_label(s);
        let l_dist_done = a64_new_label(s);
        let l_dir_lp = a64_new_label(s);
        let l_dir_norm = a64_new_label(s);
        let l_dir_b0 = a64_new_label(s);
        let l_st10 = a64_new_label(s);
        let l_st_m_done = a64_new_label(s);

        // Rotate reps: rep3=rep2, rep2=rep1, rep1=rep0
        a64_mov_rr(s, false, 14, 15);
        a64_mov_rr(s, false, 15, 28);
        a64_mov_rr(s, false, 28, 27);

        // W12 = len = dec_len(LZ2_LEN_CODER)
        a64_movz(s, true, 11, LZ2_LEN_CODER as u32, 0);
        a64_bl(s, l_dec_len);
        a64_mov_rr(s, false, 12, 6);

        // lctx = min(len - 2, 3)
        a64_sub_imm(s, false, 4, 12, 2);
        a64_movz(s, false, 5, 3, 0);
        a64_subs_rr(s, false, 31, 4, 5);
        a64_emit(s, 0x1A853084); // csel w4, w4, w5, lo
        a64c_lsl_imm(s, 4, 4, 6); // lctx * 64
        a64_add_imm(s, true, 4, 4, LZ2_POS_SLOT as u32);
        a64_movz(s, false, 5, 6, 0);
        a64_bl(s, l_dec_tree); // W6 = pos_slot (0..63)

        a64c_cmp_wi(s, 6, 4, 3, l_slot_small);
        // fb (W13) = (slot >> 1) - 1; base (W27) = (2 | (slot & 1)) << fb
        a64c_lsr_imm(s, 13, 6, 1);
        a64_sub_imm(s, false, 13, 13, 1);
        a64_movz(s, false, 5, 1, 0);
        a64_and(s, false, 27, 6, 5);
        a64_movz(s, false, 5, 2, 0);
        a64_orr(s, false, 27, 27, 5);
        a64_lslv(s, false, 27, 27, 13);

        a64c_cmp_wi(s, 6, 14, 2, l_slot_big);
        // slot 4..13: dec_rev(LZ2_SPEC_POS + base - slot, fb)
        a64_movz(s, true, 4, LZ2_SPEC_POS as u32, 0);
        a64_add_rr(s, true, 4, 4, 27);
        a64_sub_rr(s, true, 4, 4, 6);
        a64_mov_rr(s, false, 5, 13);
        a64_bl(s, l_dec_rev);
        a64_add_rr(s, false, 27, 27, 6);
        a64_b(s, l_dist_done);

        // slot >= 14: direct bits (fb - 4), then align rev tree (4 bits)
        a64_bind(s, l_slot_big);
        a64_sub_imm(s, false, 5, 13, 4); // n = fb - 4
        a64_movz(s, false, 10, 0, 0);    // acc = 0
        a64_bind(s, l_dir_lp);
        a64c_lsr_imm(s, 22, 22, 1);      // range >>= 1
        a64c_lsl_imm(s, 10, 10, 1);      // acc <<= 1
        a64c_cmp_w(s, 23, 22, 3, l_dir_b0); // if code < range -> bit 0
        a64_sub_rr(s, false, 23, 23, 22);
        a64_add_imm(s, false, 10, 10, 1);
        a64_bind(s, l_dir_b0);
        a64c_lsr_imm(s, 2, 22, 24);
        a64c_cmp_wi(s, 2, 0, 1, l_dir_norm);
        a64c_lsl_imm(s, 22, 22, 8);
        a64c_lsl_imm(s, 23, 23, 8);
        a64c_ldrb_post(s, 2, 19);
        a64_orr(s, false, 23, 23, 2);
        a64_bind(s, l_dir_norm);
        a64_sub_imm(s, false, 5, 5, 1);
        a64c_cmp_wi(s, 5, 0, 1, l_dir_lp);
        a64c_lsl_imm(s, 10, 10, 4);
        a64_add_rr(s, false, 27, 27, 10);
        a64_movz(s, true, 4, LZ2_ALIGN as u32, 0);
        a64_movz(s, false, 5, 4, 0);
        a64_bl(s, l_dec_rev);
        a64_add_rr(s, false, 27, 27, 6);
        a64_b(s, l_dist_done);

        a64_bind(s, l_slot_small);
        a64_mov_rr(s, false, 27, 6);

        a64_bind(s, l_dist_done);
        // state = (state < 7) ? 7 : 10
        a64c_cmp_wi(s, 26, 7, 2, l_st10);
        a64_movz(s, false, 26, 7, 0);
        a64_b(s, l_st_m_done);
        a64_bind(s, l_st10);
        a64_movz(s, false, 26, 10, 0);
        a64_bind(s, l_st_m_done);
        a64_b(s, l_copy);
    }

    // === Rep match ===
    a64_bind(s, l_rep);
    {
        let l_rep_not0 = a64_new_label(s);
        let l_rep_len = a64_new_label(s);
        let l_rep_not1 = a64_new_label(s);
        let l_rep3 = a64_new_label(s);
        let l_sr11 = a64_new_label(s);
        let l_sr_done = a64_new_label(s);
        let l_rl11 = a64_new_label(s);
        let l_rl_done = a64_new_label(s);

        a64_add_imm(s, true, 0, 26, LZ2_IS_REP0 as u32);
        a64_bl(s, l_dec_bit);
        a64c_cmp_wi(s, 0, 0, 1, l_rep_not0);
        // rep0: check short rep at LZ2_IS_REP0_LNG + (state << 2) + pos_state
        a64c_lsl_imm(s, 0, 26, 2);
        a64_orr(s, false, 0, 0, 8);
        a64_add_imm(s, true, 0, 0, LZ2_IS_REP0_LNG as u32);
        a64_bl(s, l_dec_bit);
        a64c_cmp_wi(s, 0, 0, 1, l_rep_len);
        // Short rep (len = 1):
        a64c_cmp_wi(s, 26, 7, 2, l_sr11);
        a64_movz(s, false, 26, 9, 0);
        a64_b(s, l_sr_done);
        a64_bind(s, l_sr11);
        a64_movz(s, false, 26, 11, 0);
        a64_bind(s, l_sr_done);
        a64_movz(s, false, 12, 1, 0);
        a64_b(s, l_copy);

        a64_bind(s, l_rep_not0);
        a64_add_imm(s, true, 0, 26, LZ2_IS_REP1 as u32);
        a64_bl(s, l_dec_bit);
        a64c_cmp_wi(s, 0, 0, 1, l_rep_not1);
        // swap rep0 <-> rep1
        a64_mov_rr(s, false, 4, 28);
        a64_mov_rr(s, false, 28, 27);
        a64_mov_rr(s, false, 27, 4);
        a64_b(s, l_rep_len);

        a64_bind(s, l_rep_not1);
        a64_add_imm(s, true, 0, 26, LZ2_IS_REP2 as u32);
        a64_bl(s, l_dec_bit);
        a64c_cmp_wi(s, 0, 0, 1, l_rep3);
        // rep2 -> rep0
        a64_mov_rr(s, false, 4, 15);
        a64_mov_rr(s, false, 15, 28);
        a64_mov_rr(s, false, 28, 27);
        a64_mov_rr(s, false, 27, 4);
        a64_b(s, l_rep_len);

        a64_bind(s, l_rep3);
        a64_mov_rr(s, false, 4, 14);
        a64_mov_rr(s, false, 14, 15);
        a64_mov_rr(s, false, 15, 28);
        a64_mov_rr(s, false, 28, 27);
        a64_mov_rr(s, false, 27, 4);

        a64_bind(s, l_rep_len);
        a64_movz(s, true, 11, LZ2_REP_LEN as u32, 0);
        a64_bl(s, l_dec_len);
        a64_mov_rr(s, false, 12, 6);
        a64c_cmp_wi(s, 26, 7, 2, l_rl11);
        a64_movz(s, false, 26, 8, 0);
        a64_b(s, l_rl_done);
        a64_bind(s, l_rl11);
        a64_movz(s, false, 26, 11, 0);
        a64_bind(s, l_rl_done);
    }

    // === Copy W12 bytes from dst - (rep0 + 1) to dst ===
    a64_bind(s, l_copy);
    {
        let l_cp = a64_new_label(s);
        a64_add_imm(s, true, 4, 27, 1);
        a64_sub_rr(s, true, 4, 20, 4);
        a64_bind(s, l_cp);
        a64c_ldrb_post(s, 5, 4);
        a64c_strb_post(s, 5, 20);
        a64_sub_imm(s, false, 12, 12, 1);
        a64c_cmp_wi(s, 12, 0, 1, l_cp);
        a64_b(s, l_main);
    }

    // === Post-decompression: reverse ARM64 BCJ, move rodata, install trampoline, flush cache, mprotect ===
    a64_bind(s, l_after_lz);

    // 1. Reverse ARM64 BCJ on [code_vaddr .. code_vaddr + code_len]
    {
        let l_bcj_lp = a64_new_label(s);
        let l_bcj_next = a64_new_label(s);
        let l_bcj_done = a64_new_label(s);
        a64_mov_rr(s, true, 0, 9);               // ptr = code_vaddr
        a64_movz(s, true, 1, 0, 0);              // word_idx = 0
        a64_mov_imm64(s, 2, code_len >> 2);      // nwords
        a64_mov_imm64(s, 3, 0x7C000000);
        a64_mov_imm64(s, 4, 0x14000000);
        a64_mov_imm64(s, 5, 0x03FFFFFF);
        a64_mov_imm64(s, 6, 0xFC000000);
        a64_bind(s, l_bcj_lp);
        a64_cmp(s, 1, 2, 2, l_bcj_done);
        a64_emit(s, 0xB9400007);                 // ldr w7, [x0]
        a64_and(s, false, 10, 7, 3);
        a64c_cmp_w(s, 10, 4, 1, l_bcj_next);
        a64_sub_rr(s, false, 10, 7, 1);
        a64_and(s, false, 10, 10, 5);
        a64_and(s, false, 7, 7, 6);
        a64_orr(s, false, 7, 7, 10);
        a64_emit(s, 0xB9000007);                 // str w7, [x0]
        a64_bind(s, l_bcj_next);
        a64_add_imm(s, true, 0, 0, 4);
        a64_add_imm(s, true, 1, 1, 1);
        a64_b(s, l_bcj_lp);
        a64_bind(s, l_bcj_done);
    }

    // 2. Move rodata backward from [code_vaddr + code_len .. +ro_len] to [ro_vaddr .. +ro_len]
    if ro_len > 0 && ro_vaddr > code_vaddr + code_len {
        let l_mv = a64_new_label(s);
        a64_mov_imm64(s, 0, code_vaddr + code_len + ro_len);
        a64_mov_imm64(s, 1, ro_vaddr + ro_len);
        a64_mov_imm64(s, 2, ro_len);
        a64_bind(s, l_mv);
        a64_emit(s, 0x385FFC03); // ldrb w3, [x0, #-1]!
        a64_emit(s, 0x381FFC23); // strb w3, [x1, #-1]!
        a64_sub_imm(s, true, 2, 2, 1);
        a64_cmp(s, 2, 31, 1, l_mv);
    }

    // 3. Install 2-instruction self-unmapping trampoline at tramp_vaddr: `svc #0; br x19`
    a64_mov_imm64(s, 0, tramp_vaddr);
    a64_mov_imm64(s, 1, 0xD4000001); // svc #0
    a64_emit(s, 0xB9000001);         // str w1, [x0]
    a64_mov_imm64(s, 1, 0xD61F0260); // br x19
    a64_emit(s, 0xB9000401);         // str w1, [x0, #4]

    // 4. Data/instruction cache maintenance over the code and the 8-byte trampoline
    {
        let l_dc = a64_new_label(s);
        let l_ic = a64_new_label(s);
        a64_mov_rr(s, true, 0, 9);
        a64_mov_imm64(s, 1, tramp_vaddr + 8);
        a64_emit(s, 0xD53B0023); // mrs x3, ctr_el0
        a64_emit(s, 0xD3504C64); // ubfx x4, x3, #16, #4 (DminLine)
        a64_emit(s, 0x92400C65); // and x5, x3, #15 (IminLine)
        a64_mov_imm64(s, 2, 4);
        a64_lslv(s, true, 4, 2, 4);
        a64_lslv(s, true, 5, 2, 5);
        a64_bind(s, l_dc);
        a64_emit(s, 0xD50B7B20); // dc cvau, x0
        a64_add_rr(s, true, 0, 0, 4);
        a64_cmp(s, 0, 1, 3, l_dc);
        a64_emit(s, 0xD5033B9F); // dsb ish
        a64_mov_rr(s, true, 0, 9);
        a64_bind(s, l_ic);
        a64_emit(s, 0xD50B7520); // ic ivau, x0
        a64_add_rr(s, true, 0, 0, 5);
        a64_cmp(s, 0, 1, 3, l_ic);
        a64_emit(s, 0xD5033B9F); // dsb ish
        a64_emit(s, 0xD5033FDF); // isb
    }

    // 5. Strict W^X mprotect: code -> RX (5), rodata -> R (1)
    a64_mov_rr(s, true, 0, 9);
    a64_mov_imm64(s, 1, ro_vaddr - code_vaddr);
    a64_movz(s, true, 2, 5, 0);
    a64_syscall(s, 226);
    a64_cbz(s, true, 0, true, l_fail);
    if ro_len > 0 {
        a64_mov_imm64(s, 0, ro_vaddr);
        a64_mov_imm64(s, 1, align_up(ro_len, 65536));
        a64_movz(s, true, 2, 1, 0);
        a64_syscall(s, 226);
        a64_cbz(s, true, 0, true, l_fail);
    }

    // 6. Restore original Linux SP, set up SYS_munmap(stub_vaddr, stub_map_len), and jump to trampoline!
    let l_stub_len_lo = a64_new_label(s);
    a64_add_imm(s, true, 31, 25, 0);         // sp = x25
    a64_mov_imm64(s, 0, stub_vaddr);         // x0 = stub_vaddr
    a64_bind(s, l_stub_len_lo);
    a64_movz(s, true, 1, 0, 0);              // x1 = stub_map_len (patched below)
    a64_movk(s, true, 1, 0, 1);
    a64_movk(s, true, 1, 0, 2);
    a64_movk(s, true, 1, 0, 3);
    a64_movz(s, true, 8, 215, 0);            // SYS_munmap
    a64_mov_imm64(s, 19, entry_vaddr);       // target entry after munmap
    a64_mov_imm64(s, 9, tramp_vaddr);
    a64c_br(s, 9);

    if !a64_patch(s) { return false; }

    let hdr_len: u64 = 128; // 64B ELF64 ehdr + 56B single PT_LOAD + 8B pad
    let stub_code_len: u64 = (s.words.len * 4) as u64;
    let payload_vaddr = stub_vaddr + hdr_len + stub_code_len;
    let total_file_len = hdr_len + stub_code_len + (comp.len as u64);
    let stub_map_len = align_up(total_file_len, 65536);

    // Patch payload_vaddr into X19 movz/movk sequence and stub_map_len into X1 movz/movk sequence.
    let pw = s.labels[l_payload_lo];
    s.words[pw]     = 0xD2800000 | (((payload_vaddr & 0xFFFF) as u32) << 5) | 19;
    s.words[pw + 1] = 0xF2A00000 | ((((payload_vaddr >> 16) & 0xFFFF) as u32) << 5) | 19;
    s.words[pw + 2] = 0xF2C00000 | ((((payload_vaddr >> 32) & 0xFFFF) as u32) << 5) | 19;
    s.words[pw + 3] = 0xF2E00000 | ((((payload_vaddr >> 48) & 0xFFFF) as u32) << 5) | 19;

    let sw = s.labels[l_stub_len_lo];
    s.words[sw]     = 0xD2800000 | (((stub_map_len & 0xFFFF) as u32) << 5) | 1;
    s.words[sw + 1] = 0xF2A00000 | ((((stub_map_len >> 16) & 0xFFFF) as u32) << 5) | 1;
    s.words[sw + 2] = 0xF2C00000 | ((((stub_map_len >> 32) & 0xFFFF) as u32) << 5) | 1;
    s.words[sw + 3] = 0xF2E00000 | ((((stub_map_len >> 48) & 0xFFFF) as u32) << 5) | 1;

    // Only emit compressed ELF if strictly smaller than uncompressed static ELF.
    let plain_ro = static_ro_offset(code_len, ro_len, true);
    let plain_len = if plain_ro == ELF_PACKED_RO { ELF_CODE_OFFSET + code_len }
        else if ro_len > 0 { plain_ro + ro_len }
        else { ELF_CODE_OFFSET + code_len };
    if total_file_len >= plain_len { return false; }

    // 3. Emit single-PT_LOAD (PF_R | PF_X) Linux AArch64 ELF64.
    out.push(0x7F); out.push('E'); out.push('L'); out.push('F');
    out.push(2); out.push(1); out.push(1); out.push(0);
    push_zeros(out, 8);
    binary::write_u16le(out, ET_EXEC);
    binary::write_u16le(out, EM_AARCH64);
    binary::write_u32le(out, 1);
    binary::write_u64le(out, stub_vaddr + hdr_len); // e_entry
    binary::write_u64le(out, 64);                   // e_phoff
    binary::write_u64le(out, 0);                    // e_shoff
    binary::write_u32le(out, 0);                    // e_flags
    binary::write_u16le(out, 64);                   // e_ehsize
    binary::write_u16le(out, 56);                   // e_phentsize
    binary::write_u16le(out, 1);                    // e_phnum = 1
    binary::write_u16le(out, 0);
    binary::write_u16le(out, 0);
    binary::write_u16le(out, 0);

    // PHDR 0: single RX PT_LOAD covering ehdr + phdr + stub + compressed payload
    binary::write_u32le(out, 1); // PT_LOAD
    binary::write_u32le(out, 5); // PF_R | PF_X
    binary::write_u64le(out, 0);
    binary::write_u64le(out, stub_vaddr);
    binary::write_u64le(out, stub_vaddr);
    binary::write_u64le(out, total_file_len);
    binary::write_u64le(out, total_file_len);
    binary::write_u64le(out, 65536);

    push_zeros(out, 8); // align to 128
    for w in s.words { binary::write_u32le(out, w); }
    out.append(comp);
    return true;
}
