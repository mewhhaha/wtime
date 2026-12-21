namespace waot;

import std;
import binary;
import aot.elf;
import aot.x64_asm;

// Standard LZMA1 (lc=3, lp=0, pb=0) probability table offsets (7,151 u16s = 14,302 B).
// pb=0 is optimal for variable-length x86-64 code and simplifies both encoder and stub.
const LZ_IS_MATCH: i64    = 0;     // 12
const LZ_IS_REP: i64      = 12;    // 12
const LZ_IS_REP0: i64     = 24;    // 12
const LZ_IS_REP1: i64     = 36;    // 12
const LZ_IS_REP2: i64     = 48;    // 12
const LZ_IS_REP0_LNG: i64 = 60;    // 12
const LZ_POS_SLOT: i64    = 72;    // 4 * 64 = 256
const LZ_SPEC_POS: i64    = 328;   // 115
const LZ_ALIGN: i64       = 443;   // 16
const LZ_LEN_CODER: i64   = 459;   // 2 + 8 + 8 + 256 = 274
const LZ_REP_LEN: i64     = 733;   // 274
const LZ_LITERAL: i64     = 1007;  // 8 * 768 = 6144
const LZ_PROBS_TOTAL: i64 = 7151;

// Reversible x86-64 BCJ filter: converts rel32 operands of E8/E9 (call/jmp)
// and 0F 80..8F (jcc rel32) to absolute offsets.
fn x64_bcj_encode(code: u8[>..]&) {
    let n = code.len;
    var i: i64 = 0;
    while i + 5 <= n {
        let op = code[i];
        if op == 0xE8 || op == 0xE9 {
            let v = binary::u32le(code, i + 1) + ((i + 5) as! u32);
            code[i + 1] = v as! u8;
            code[i + 2] = (v >> 8) as! u8;
            code[i + 3] = (v >> 16) as! u8;
            code[i + 4] = (v >> 24) as! u8;
            i += 5;
        } else if op == 0x0F && i + 6 <= n && code[i + 1] >= 0x80 && code[i + 1] <= 0x8F {
            let v = binary::u32le(code, i + 2) + ((i + 6) as! u32);
            code[i + 2] = v as! u8;
            code[i + 3] = (v >> 8) as! u8;
            code[i + 4] = (v >> 16) as! u8;
            code[i + 5] = (v >> 24) as! u8;
            i += 6;
        } else {
            i += 1;
        }
    }
}

struct LzmaEncoder {
    low: u64 = 0,
    range: u32 = 0xFFFFFFFF,
    cache: u8 = 0,
    cache_size: u64 = 1,
    probs: u16[>..] = [],
}

fn lz_shift_low(e: LzmaEncoder&, out: u8[>..]&) {
    let low32 = e.low as! u32;
    let hi = e.low >> 32;
    if low32 < 0xFF000000 || hi != 0 {
        var temp = e.cache;
        let carry = hi as! u8;
        loop {
            out.push((temp + carry) as! u8);
            temp = 0xFF;
            e.cache_size -= 1;
            if e.cache_size == 0 { break; }
        }
        e.cache = ((low32 >> 24) & 0xFF) as! u8;
    }
    e.cache_size += 1;
    e.low = ((low32 << 8) as u64);
}

fn lz_bit(e: LzmaEncoder&, out: u8[>..]&, idx: i64, bit: u32) {
    let p = e.probs[idx] as u32;
    let bound = (e.range >> 11) * p;
    if bit == 0 {
        e.range = bound;
        e.probs[idx] = (p + ((2048 - p) >> 5)) as! u16;
    } else {
        e.low += bound as u64;
        e.range -= bound;
        e.probs[idx] = (p - (p >> 5)) as! u16;
    }
    if e.range < 0x01000000 {
        e.range <<= 8;
        lz_shift_low(e, out);
    }
}

fn lz_tree(e: LzmaEncoder&, out: u8[>..]&, base: i64, nbits: i64, sym: u32) {
    var m: i64 = 1;
    var i = nbits - 1;
    while i >= 0 {
        let bit = (sym >> (i as u32)) & 1;
        lz_bit(e, out, base + m, bit);
        m = (m << 1) | (bit as i64);
        i -= 1;
    }
}

fn lz_rev_tree(e: LzmaEncoder&, out: u8[>..]&, base: i64, nbits: i64, sym_in: u32) {
    var m: i64 = 1;
    var sym = sym_in;
    for _ in 0..nbits {
        let bit = sym & 1;
        lz_bit(e, out, base + m, bit);
        m = (m << 1) | (bit as i64);
        sym >>= 1;
    }
}

fn lz_direct(e: LzmaEncoder&, out: u8[>..]&, val: u32, nbits: i64) {
    var i = nbits - 1;
    while i >= 0 {
        e.range >>= 1;
        if ((val >> (i as u32)) & 1) != 0 { e.low += e.range as u64; }
        if e.range < 0x01000000 {
            e.range <<= 8;
            lz_shift_low(e, out);
        }
        i -= 1;
    }
}

fn lz_enc_len(e: LzmaEncoder&, out: u8[>..]&, base: i64, len: i64) {
    let l = len - 2;
    if l < 8 {
        lz_bit(e, out, base, 0);
        lz_tree(e, out, base + 2, 3, l as u32);
    } else if l < 16 {
        lz_bit(e, out, base, 1);
        lz_bit(e, out, base + 1, 0);
        lz_tree(e, out, base + 10, 3, (l - 8) as u32);
    } else {
        lz_bit(e, out, base, 1);
        lz_bit(e, out, base + 1, 1);
        lz_tree(e, out, base + 18, 8, (l - 16) as u32);
    }
}

fn lz_pos_slot(d: u32) -> i64 {
    if d < 4 { return d as i64; }
    var x = d;
    var msb: u32 = 0;
    if (x >> 16) != 0 { msb += 16; x >>= 16; }
    if (x >> 8) != 0 { msb += 8; x >>= 8; }
    if (x >> 4) != 0 { msb += 4; x >>= 4; }
    if (x >> 2) != 0 { msb += 2; x >>= 2; }
    if (x >> 1) != 0 { msb += 1; }
    return ((msb << 1) + ((d >> (msb - 1)) & 1)) as i64;
}

fn lz_enc_dist(e: LzmaEncoder&, out: u8[>..]&, len: i64, dist: u32) {
    let lctx = if len - 2 > 3 { 3 } else { len - 2 };
    let slot = lz_pos_slot(dist);
    lz_tree(e, out, LZ_POS_SLOT + lctx * 64, 6, slot as u32);
    if slot >= 4 {
        let fb = (slot >> 1) - 1;
        let base = ((2 | ((slot as u32) & 1)) << (fb as u32));
        let rem = dist - base;
        if slot < 14 {
            lz_rev_tree(e, out, LZ_SPEC_POS + (base as i64) - slot, fb, rem);
        } else {
            lz_direct(e, out, rem >> 4, fb - 4);
            lz_rev_tree(e, out, LZ_ALIGN, 4, rem & 15);
        }
    }
}

fn lz_h4(src: const u8[:], p: i64) -> i64 {
    let v = binary::u32le(src, p);
    return ((v * 0x9E3779B1) >> 12) as i64; // 20-bit hash (1M buckets)
}

fn lz_h3(src: const u8[:], p: i64) -> i64 {
    let v = (src[p] as u32) | ((src[p + 1] as u32) << 8) | ((src[p + 2] as u32) << 16);
    return ((v * 0x9E3779B1) >> 16) as i64; // 16-bit hash
}

fn lz_match_len_from(src: const u8[:], n: i64, a: i64, b: i64, start_k: i64) -> i64 {
    var lim: i64 = 273;
    if a + lim > n { lim = n - a; }
    var k = start_k;
    while k + 8 <= lim && binary::u64le(src, a + k) == binary::u64le(src, b + k) {
        k += 8;
    }
    while k + 4 <= lim && binary::u32le(src, a + k) == binary::u32le(src, b + k) {
        k += 4;
    }
    while k < lim && src[a + k] == src[b + k] { k += 1; }
    return k;
}

fn lz_score(len: i64, dist: u32, is_rep: i64) -> i64 {
    // True LZMA bit-cost model (~6 bits/literal, ~slot/2 distance extra bits).
    let cost = if is_rep == 1 { 3 } else if is_rep == 2 { 6 } else { 8 + (lz_pos_slot(dist) >> 1) };
    return len * 6 - cost;
}

// Fast pure-Goose LZMA1 (lc=3, lp=0, pb=0, dict=4 MiB) encoder.
fn x64_lzma_encode(src: const u8[:], out: u8[>..]&, high_ratio: bool = false) {
    let n = src.len;
    var e = LzmaEncoder {};
    e.probs.resize(LZ_PROBS_TOTAL, 1024);

    let wsize: i64 = if n < (1 << 22) {
        var s: i64 = 65536;
        while s < n { s <<= 1; }
        s
    } else { 1 << 22 };
    let wmask = wsize - 1;
    let h4_bits: u32 = if high_ratio {
        if n < 524288 { 18 } else { 20 }
    } else {
        if n < 524288 { 16 } else { 18 }
    };
    let h4_size: i64 = (1 as i64) << (h4_bits as u64);
    let h4_shift: u32 = 32 - h4_bits;
    let max_chain: i64 = if high_ratio { 16 } else { 3 };
    let ins_skip: i64 = if high_ratio { 48 } else { 16 };

    var head4: i32[>..] = [];
    head4.resize(h4_size, -1);
    var head3: i32[>..] = [];
    if high_ratio { head3.resize(65536, -1); }
    var prev: i32[>..] = [];
    prev.resize(wsize, -1);

    var reps: u32[4] = [0, 0, 0, 0];
    var state: i64 = 0;
    var pos: i64 = 0;
    var ins_pos: i64 = 0;

    while pos < n {
        if ins_pos < pos {
            if pos - ins_pos > ins_skip {
                // Insert up to 2 positions after the previous match start and up to 2 before pos.
                if !high_ratio && ins_pos + 5 <= pos && ins_pos + 4 <= n {
                    let ka = ((binary::u32le(src, ins_pos) * 0x9E3779B1) >> h4_shift) as i64;
                    prev[ins_pos & wmask] = head4[ka];
                    head4[ka] = ins_pos as! i32;
                }
                ins_pos = pos - (if high_ratio { 4 } else { 2 });
            }
            while ins_pos < pos {
                if ins_pos + 4 <= n {
                    let k4 = ((binary::u32le(src, ins_pos) * 0x9E3779B1) >> h4_shift) as i64;
                    prev[ins_pos & wmask] = head4[k4];
                    head4[k4] = ins_pos as! i32;
                    if high_ratio { head3[lz_h3(src, ins_pos)] = ins_pos as! i32; }
                }
                ins_pos += 1;
            }
        }
        var best_len: i64 = 1;
        var best_rep: i64 = -1;
        var best_score: i64 = 0;
        var best_dist: u32 = 0;

        // 1. Check all 4 rep distances first.
        var best_rep_len: i64 = 0;
        var best_rep_idx: i64 = -1;
        let rep_early: i64 = if high_ratio { 128 } else { 32 };
        for r in 0..4 {
            let d = (reps[r] as i64) + 1;
            if d <= pos && src[pos - d] == src[pos] {
                let l = lz_match_len_from(src, n, pos, pos - d, 1);
                if l > best_rep_len {
                    best_rep_len = l;
                    best_rep_idx = r;
                    if l >= rep_early { break; }
                }
            }
        }
        if best_rep_len >= 2 {
            best_len = best_rep_len;
            best_rep = best_rep_idx;
            best_score = lz_score(best_len, 0, if best_rep == 0 { 1 } else { 2 });
        }

        // 2. Check 3-byte hash (high_ratio only) and 4-byte hash chain.
        var pos_u32: u32 = 0;
        var pos_h4: i64 = 0;
        if pos + 4 <= n {
            pos_u32 = binary::u32le(src, pos);
            pos_h4 = ((pos_u32 * 0x9E3779B1) >> h4_shift) as i64;
        }
        let early_stop: i64 = if high_ratio { 64 } else { 24 };
        if best_len < early_stop && pos + 4 <= n {
            if high_ratio {
                let c3 = head3[lz_h3(src, pos)] as i64;
                if c3 >= 0 && pos - c3 <= 32768 && src[c3] == src[pos] && src[c3 + 1] == src[pos + 1] && src[c3 + 2] == src[pos + 2] {
                    let l = lz_match_len_from(src, n, pos, c3, 3);
                    let sc = lz_score(l, (pos - c3 - 1) as u32, 0);
                    if sc > best_score {
                        best_score = sc;
                        best_len = l;
                        best_dist = (pos - c3 - 1) as u32;
                        best_rep = -1;
                    }
                }
            }
            var cur = head4[pos_h4] as i64;
            var steps = max_chain;
            while cur >= 0 && steps > 0 {
                steps -= 1;
                let dist = pos - cur;
                if dist > wmask { break; }
                if (best_len < 4 || (pos + best_len < n && (src[cur + best_len - 1] == src[pos + best_len - 1] || src[cur + best_len] == src[pos + best_len])))
                    && binary::u32le(src, cur) == pos_u32 {
                    let l = lz_match_len_from(src, n, pos, cur, 4);
                    let sc = lz_score(l, (dist - 1) as u32, 0);
                    if sc > best_score {
                        best_score = sc;
                        best_len = l;
                        best_dist = (dist - 1) as u32;
                        best_rep = -1;
                        if l >= early_stop { break; }
                    }
                }
                let nxt = prev[cur & wmask] as i64;
                if nxt >= cur { break; }
                cur = nxt;
            }
        }

        // Insert current position before optional lazy-1 peek.
        if pos + 4 <= n {
            prev[pos & wmask] = head4[pos_h4];
            head4[pos_h4] = pos as! i32;
            if high_ratio { head3[lz_h3(src, pos)] = pos as! i32; }
        }
        ins_pos = pos + 1;

        // 3. Lazy-1 peek at pos + 1 (full in high_ratio; single-probe fast peek in default mode).
        let lazy_lim: i64 = if high_ratio { 32 } else { 12 };
        if best_len >= 2 && best_len < lazy_lim && pos + 5 <= n {
            let p1 = pos + 1;
            var nscore: i64 = 0;
            if high_ratio {
                for r in 0..4 {
                    let d = (reps[r] as i64) + 1;
                    if d <= p1 && src[p1 - d] == src[p1] {
                        let l = lz_match_len_from(src, n, p1, p1 - d, 1);
                        if l >= 2 {
                            let sc = lz_score(l, 0, if r == 0 { 1 } else { 2 });
                            if sc > nscore { nscore = sc; }
                        }
                    }
                }
                let c3p = head3[lz_h3(src, p1)] as i64;
                if c3p >= 0 && p1 - c3p <= 16384 && src[c3p] == src[p1] && src[c3p + 1] == src[p1 + 1] && src[c3p + 2] == src[p1 + 2] {
                    let l = lz_match_len_from(src, n, p1, c3p, 3);
                    let sc = lz_score(l, (p1 - c3p - 1) as u32, 0);
                    if sc > nscore { nscore = sc; }
                }
            } else {
                let d0 = (reps[0] as i64) + 1;
                if d0 <= p1 && src[p1 - d0] == src[p1] {
                    let l = lz_match_len_from(src, n, p1, p1 - d0, 1);
                    if l >= 2 {
                        let sc = lz_score(l, 0, 1);
                        if sc > nscore { nscore = sc; }
                    }
                }
            }
            let p1_u32 = binary::u32le(src, p1);
            let p1_h4 = ((p1_u32 * 0x9E3779B1) >> h4_shift) as i64;
            var cur = head4[p1_h4] as i64;
            var steps = if high_ratio { max_chain >> 1 } else { 1 };
            while cur >= 0 && steps > 0 {
                steps -= 1;
                let dist = p1 - cur;
                if dist > wmask { break; }
                if binary::u32le(src, cur) == p1_u32 {
                    let l = lz_match_len_from(src, n, p1, cur, 4);
                    let sc = lz_score(l, (dist - 1) as u32, 0);
                    if sc > nscore {
                        nscore = sc;
                        if l >= lazy_lim { break; }
                    }
                }
                let nxt = prev[cur & wmask] as i64;
                if nxt >= cur { break; }
                cur = nxt;
            }
            if nscore > best_score + 4 {
                best_len = 1;
                best_rep = -1;
            }
        }

        // 4. Emit token.
        let rep0_d = (reps[0] as i64) + 1;
        if best_len == 1 && rep0_d <= pos && src[pos - rep0_d] == src[pos] {
            lz_bit(e, out, LZ_IS_MATCH + state, 1);
            lz_bit(e, out, LZ_IS_REP + state, 1);
            lz_bit(e, out, LZ_IS_REP0 + state, 0);
            lz_bit(e, out, LZ_IS_REP0_LNG + state, 0);
            state = if state < 7 { 9 } else { 11 };
            pos += 1;
        } else if best_len == 1 {
            lz_bit(e, out, LZ_IS_MATCH + state, 0);
            let prev_b: u8 = if pos > 0 { src[pos - 1] } else { 0 };
            let lit_base = LZ_LITERAL + (((prev_b >> 5) as i64) * 768);
            let cur_b = src[pos] as u32;
            var sym: i64 = 1;
            if state >= 7 {
                var mb = src[pos - (reps[0] as i64) - 1] as u32;
                var i: i64 = 7;
                while i >= 0 {
                    let mbit = (mb >> 7) & 1;
                    mb = (mb << 1) & 0xFF;
                    let bit = (cur_b >> (i as u32)) & 1;
                    lz_bit(e, out, lit_base + (((1 + mbit) << 8) as i64) + sym, bit);
                    sym = (sym << 1) | (bit as i64);
                    if mbit != bit {
                        var j = i - 1;
                        while j >= 0 {
                            let b2 = (cur_b >> (j as u32)) & 1;
                            lz_bit(e, out, lit_base + sym, b2);
                            sym = (sym << 1) | (b2 as i64);
                            j -= 1;
                        }
                        break;
                    }
                    i -= 1;
                }
            } else {
                var i: i64 = 7;
                while i >= 0 {
                    let bit = (cur_b >> (i as u32)) & 1;
                    lz_bit(e, out, lit_base + sym, bit);
                    sym = (sym << 1) | (bit as i64);
                    i -= 1;
                }
            }
            state = if state < 4 { 0 } else if state < 10 { state - 3 } else { state - 6 };
            pos += 1;
        } else if best_rep >= 0 {
            lz_bit(e, out, LZ_IS_MATCH + state, 1);
            lz_bit(e, out, LZ_IS_REP + state, 1);
            if best_rep == 0 {
                lz_bit(e, out, LZ_IS_REP0 + state, 0);
                lz_bit(e, out, LZ_IS_REP0_LNG + state, 1);
            } else {
                lz_bit(e, out, LZ_IS_REP0 + state, 1);
                if best_rep == 1 {
                    lz_bit(e, out, LZ_IS_REP1 + state, 0);
                    let d = reps[1]; reps[1] = reps[0]; reps[0] = d;
                } else {
                    lz_bit(e, out, LZ_IS_REP1 + state, 1);
                    if best_rep == 2 {
                        lz_bit(e, out, LZ_IS_REP2 + state, 0);
                        let d = reps[2]; reps[2] = reps[1]; reps[1] = reps[0]; reps[0] = d;
                    } else {
                        lz_bit(e, out, LZ_IS_REP2 + state, 1);
                        let d = reps[3]; reps[3] = reps[2]; reps[2] = reps[1]; reps[1] = reps[0]; reps[0] = d;
                    }
                }
            }
            lz_enc_len(e, out, LZ_REP_LEN, best_len);
            state = if state < 7 { 8 } else { 11 };
            pos += best_len;
        } else {
            lz_bit(e, out, LZ_IS_MATCH + state, 1);
            lz_bit(e, out, LZ_IS_REP + state, 0);
            lz_enc_len(e, out, LZ_LEN_CODER, best_len);
            lz_enc_dist(e, out, best_len, best_dist);
            reps[3] = reps[2]; reps[2] = reps[1]; reps[1] = reps[0]; reps[0] = best_dist;
            state = if state < 7 { 7 } else { 10 };
            pos += best_len;
        }
    }
    for _ in 0..5 { lz_shift_low(e, out); }
}

// Emit a self-decompressing standalone Linux x86-64 ET_EXEC with a single RX PT_LOAD.
// Uses a branchless LZMA1 (lc=3, lp=0, pb=0) decoder + un-BCJ + strict W^X mprotect +
// self-unmapping trampoline (0 residual RSS).
fn x64_emit_compressed_elf64(
    code_in: const u8[:],
    rodata: const u8[:],
    entry_code_off: u64,
    ro_vaddr: u64,
    state_bytes: u64,
    out: u8[>..]&,
    high_ratio: bool = false,
) -> bool {
    let code_len: u64 = code_in.len as u64;
    let ro_len: u64 = rodata.len as u64;
    let uncomp_len: u64 = code_len + ro_len;
    let ro_end_pg = align_up(ro_vaddr + ro_len, 4096);
    let state_pg = align_up(state_bytes, 4096);
    let uncomp_end = ro_end_pg + state_pg;
    let map_len = uncomp_end - ELF_CODE_VADDR;
    let stub_vaddr = align_up(uncomp_end + 65536, 4096);
    let entry_vaddr = ELF_CODE_VADDR + entry_code_off;
    let tramp_vaddr = ELF_CODE_VADDR + code_len;

    // 1. Apply reversible BCJ filter to code and LZMA1-compress (bcj(code) || rodata).
    var payload: u8[>..] = [];
    payload.append(code_in);
    x64_bcj_encode(payload);
    if ro_len > 0 { payload.append(rodata); }
    var comp: u8[>..] = [];
    x64_lzma_encode(payload, comp, high_ratio);

    // 2. Assemble the pure x86-64 decompressor stub.
    // Stack frame at R15 (14,336 B):
    //   [R15 + 0 .. 14301] = probs[7151] (u16)
    //   [R15 + 14312] = rep2 (u32)
    //   [R15 + 14316] = rep3 (u32)
    //   [R15 + 14320] = original Linux RSP (u64) — frees RBP as zero-push dec_bit scratch!
    var s = X64Asm {};
    let l_dec_bit = x64_new_label(s);
    let l_dec_tree = x64_new_label(s);
    let l_dec_rev = x64_new_label(s);
    let l_dec_len = x64_new_label(s);
    let l_tramp_src = x64_new_label(s);
    let l_payload = x64_new_label(s);

    x64_mov_rr(s, true, RAX, RSP);
    x64_sub_ri(s, true, RSP, 14336);
    x64_mov_rr(s, true, R15, RSP);
    x64_mov_mr(s, true, R15, 14320, RAX);

    // Fill probs[0..7150] with 1024 (cld; rep stosw).
    x64_mov_rr(s, true, RDI, R15);
    x64_mov_ri32(s, RCX, LZ_PROBS_TOTAL as u32);
    x64_mov_ri32(s, RAX, 1024);
    s.code.append([0xFC, 0x66, 0xF3, 0xAB]);

    // mmap(0x401000, map_len, PROT_RW=3, MAP_PRIVATE|MAP_ANON|MAP_FIXED=0x32, -1, 0)
    x64_mov_ri32(s, RAX, 9);
    x64_mov_ri32(s, RDI, ELF_CODE_VADDR as u32);
    x64_mov_ri_opt(s, true, RSI, map_len);
    x64_mov_ri32(s, RDX, 3);
    x64_mov_ri32(s, R10, 0x32);
    x64_mov_ri64(s, R8, 0xFFFFFFFFFFFFFFFF);
    x64_xor_rr(s, false, R9, R9);
    x64_syscall(s);
    let l_mmap_ok = x64_new_label(s);
    x64_cmp_ri(s, true, RAX, ELF_CODE_VADDR as i32);
    x64_jcc(s, CC_E, l_mmap_ok);
    x64_mov_ri32(s, RAX, 231);
    x64_mov_ri32(s, RDI, 126);
    x64_syscall(s);
    x64_ud2(s);
    x64_bind(s, l_mmap_ok);

    // Initialize LZMA1 decoder state.
    s.code.append([0x48, 0x8D, 0x35]);
    s.fixups.push(X64Fixup { pos: s.code.len, label: l_payload, kind: 0 });
    binary::write_i32le(s.code, 0);

    x64_mov_ri32(s, R12, ELF_CODE_VADDR as u32);
    x64_mov_rr(s, true, RDI, R12);
    x64_mov_ri_opt(s, true, R13, ELF_CODE_VADDR + uncomp_len);

    // Read 5 initial range-coder bytes into R9d.
    x64_xor_rr(s, false, R9, R9);
    x64_mov_ri32(s, RCX, 5);
    let l_init_rc = x64_new_label(s);
    x64_bind(s, l_init_rc);
    x64_shift_imm(s, false, 4, R9, 8);
    s.code.append([0x0F, 0xB6, 0x06]); // movzx eax, byte [rsi]
    x64_add_ri(s, true, RSI, 1);
    x64_or_rr(s, false, R9, RAX);
    x64_sub_ri(s, false, RCX, 1);
    x64_jcc(s, CC_NE, l_init_rc);

    x64_mov_ri32(s, R8, 0xFFFFFFFF);
    x64_xor_rr(s, false, R10, R10); // state = 0
    x64_xor_rr(s, false, R11, R11); // rep0 = 0
    x64_xor_rr(s, false, R14, R14); // rep1 = 0
    x64_mov_mi32(s, false, R15, 14312, 0); // rep2 = 0
    x64_mov_mi32(s, false, R15, 14316, 0); // rep3 = 0

    // Main LZMA1 decode loop (pb=0: no pos_state).
    let l_main = x64_new_label(s);
    let l_dec_done = x64_new_label(s);
    let l_match_or_rep = x64_new_label(s);
    x64_bind(s, l_main);
    x64_cmp_rr(s, true, RDI, R13);
    x64_jcc(s, CC_AE, l_dec_done);
    x64_rex(s, true, RDX, R10, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, R10, (LZ_IS_MATCH * 2) as i32, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_match_or_rep);

    // Literal decode path.
    let l_lit_p0 = x64_new_label(s);
    let l_lit_plain = x64_new_label(s);
    let l_lit_plain_chk = x64_new_label(s);
    let l_lit_match_lp = x64_new_label(s);
    let l_lit_store = x64_new_label(s);
    let l_lit_st1 = x64_new_label(s);
    x64_xor_rr(s, false, RAX, RAX);
    x64_cmp_rr(s, true, RDI, R12);
    x64_jcc(s, CC_E, l_lit_p0);
    s.code.append([0x0F, 0xB6, 0x47, 0xFF]); // movzx eax, byte [rdi - 1]
    x64_bind(s, l_lit_p0);
    x64_shift_imm(s, false, 5, RAX, 5);
    x64_imul_rri(s, false, RAX, RAX, 768);
    x64_add_ri(s, false, RAX, LZ_LITERAL as i32);
    x64_mov_rr(s, true, RBX, RAX);
    x64_mov_ri32(s, RAX, 1);
    x64_cmp_ri(s, false, R10, 7);
    x64_jcc(s, CC_B, l_lit_plain);
    // Matched literal: ecx = dst[rdi - r11 - 1]
    x64_mov_rr(s, true, RDX, RDI);
    x64_sub_rr(s, true, RDX, R11);
    s.code.append([0x0F, 0xB6, 0x4A, 0xFF]); // movzx ecx, byte [rdx - 1]
    x64_bind(s, l_lit_match_lp);
    x64_shift_imm(s, false, 4, RCX, 1);
    x64_mov_rr(s, false, RDX, RCX);
    x64_alu_ri(s, false, 4, RDX, 0x100);
    x64_add_ri(s, false, RDX, 0x100);
    x64_add_rr(s, true, RDX, RBX);
    x64_add_rr(s, true, RDX, RAX);
    s.code.append([0x49, 0x8D, 0x14, 0x57]); // lea rdx, [r15 + rdx*2]
    x64_push(s, RAX);
    x64_call(s, l_dec_bit);
    x64_pop(s, RDX);
    x64_lea_sib_scale_w(s, false, RDX, RAX, RDX, 1); // edx = (old_sym << 1) | bit
    x64_push(s, RDX);
    x64_mov_rr(s, false, RDX, RCX);
    x64_shift_imm(s, false, 5, RDX, 8);
    x64_alu_ri(s, false, 4, RDX, 1);
    x64_cmp_rr(s, false, RDX, RAX);
    x64_pop(s, RAX);
    x64_jcc(s, CC_NE, l_lit_plain_chk);
    x64_cmp_ri(s, false, RAX, 0x100);
    x64_jcc(s, CC_B, l_lit_match_lp);
    x64_jmp(s, l_lit_store);

    x64_bind(s, l_lit_plain_chk);
    x64_cmp_ri(s, false, RAX, 0x100);
    x64_jcc(s, CC_AE, l_lit_store);
    x64_bind(s, l_lit_plain);
    x64_lea_sib_w(s, true, RDX, RBX, RAX);
    s.code.append([0x49, 0x8D, 0x14, 0x57]); // lea rdx, [r15 + rdx*2]
    x64_push(s, RAX);
    x64_call(s, l_dec_bit);
    x64_pop(s, RDX);
    x64_lea_sib_scale_w(s, false, RAX, RAX, RDX, 1);
    x64_cmp_ri(s, false, RAX, 0x100);
    x64_jcc(s, CC_B, l_lit_plain);

    x64_bind(s, l_lit_store);
    s.code.append([0x88, 0x07]); // mov [rdi], al
    x64_add_ri(s, true, RDI, 1);
    x64_cmp_ri(s, false, R10, 4);
    x64_jcc(s, CC_AE, l_lit_st1);
    x64_xor_rr(s, false, R10, R10);
    x64_jmp(s, l_main);
    x64_bind(s, l_lit_st1);
    x64_sub_ri(s, false, R10, 3);
    x64_cmp_ri(s, false, R10, 7);
    x64_jcc(s, CC_B, l_main);
    x64_sub_ri(s, false, R10, 3);
    x64_jmp(s, l_main);

    // Match or rep path.
    let l_is_rep = x64_new_label(s);
    let l_dist_ready = x64_new_label(s);
    let l_dist_hi = x64_new_label(s);
    let l_copy_match = x64_new_label(s);
    x64_bind(s, l_match_or_rep);
    x64_rex(s, true, RDX, R10, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, R10, (LZ_IS_REP * 2) as i32, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_is_rep);

    // New match: shift reps, update state, decode len and dist.
    x64_mov_rm(s, false, RAX, R15, 14312);
    x64_mov_mr(s, false, R15, 14316, RAX);
    x64_mov_mr(s, false, R15, 14312, R14);
    x64_mov_rr(s, false, R14, R11);
    x64_cmp_ri(s, false, R10, 7);
    x64_mov_ri32(s, RAX, 7);
    x64_mov_ri32(s, RDX, 10);
    x64_cmovcc(s, false, CC_AE, RAX, RDX);
    x64_mov_rr(s, false, R10, RAX);

    x64_mov_ri32(s, RBX, LZ_LEN_CODER as u32);
    x64_call(s, l_dec_len);
    x64_push(s, RAX); // save match len
    x64_sub_ri(s, false, RAX, 2);
    x64_cmp_ri(s, false, RAX, 3);
    x64_mov_ri32(s, RDX, 3);
    x64_cmovcc(s, false, CC_A, RAX, RDX);
    x64_shift_imm(s, false, 4, RAX, 6);
    x64_add_ri(s, false, RAX, LZ_POS_SLOT as i32);
    x64_mov_rr(s, true, RBX, RAX);
    x64_mov_ri32(s, RCX, 6);
    x64_call(s, l_dec_tree);
    x64_cmp_ri(s, false, RAX, 4);
    x64_jcc(s, CC_B, l_dist_ready);

    x64_mov_rr(s, false, RCX, RAX);
    x64_shift_imm(s, false, 5, RCX, 1);
    x64_sub_ri(s, false, RCX, 1); // fb
    x64_mov_rr(s, false, RBX, RAX);
    x64_alu_ri(s, false, 4, RBX, 1);
    x64_alu_ri(s, false, 1, RBX, 2); // 2 | (slot & 1)
    x64_shift_cl(s, false, 4, RBX);  // base = (2|(slot&1)) << fb
    x64_cmp_ri(s, false, RAX, 14);
    x64_jcc(s, CC_AE, l_dist_hi);

    x64_push(s, RBX);
    x64_sub_rr(s, false, RBX, RAX);
    x64_add_ri(s, false, RBX, LZ_SPEC_POS as i32);
    x64_call(s, l_dec_rev);
    x64_pop(s, RBX);
    x64_add_rr(s, false, RAX, RBX);
    x64_jmp(s, l_dist_ready);

    // Branchless direct bits loop for slot >= 14.
    x64_bind(s, l_dist_hi);
    x64_push(s, RBX);
    x64_sub_ri(s, false, RCX, 4); // fb - 4 direct bits
    x64_xor_rr(s, false, RAX, RAX);
    let l_dir_lp = x64_new_label(s);
    let l_dir_norm = x64_new_label(s);
    x64_bind(s, l_dir_lp);
    x64_shift_imm(s, false, 5, R8, 1);
    x64_sub_rr(s, false, R9, R8);
    x64_lea_sib_w(s, false, RBP, R9, R8);
    x64_cmovcc(s, false, CC_B, R9, RBP);
    s.code.append([0x0F, 0x93, 0xC2]); // setae dl
    x64_movzx_r8(s, RDX, RDX);
    x64_lea_sib_scale_w(s, false, RAX, RDX, RAX, 1);
    x64_cmp_ri(s, false, R8, 0x01000000);
    x64_jcc(s, CC_AE, l_dir_norm);
    x64_shift_imm(s, false, 4, R8, 8);
    x64_shift_imm(s, false, 4, R9, 8);
    s.code.append([0x0F, 0xB6, 0x16]); // movzx edx, byte [rsi]
    x64_add_ri(s, true, RSI, 1);
    x64_or_rr(s, false, R9, RDX);
    x64_bind(s, l_dir_norm);
    x64_sub_ri(s, false, RCX, 1);
    x64_jcc(s, CC_NE, l_dir_lp);
    x64_shift_imm(s, false, 4, RAX, 4);
    x64_pop(s, RBX);
    x64_add_rr(s, false, RBX, RAX);
    x64_push(s, RBX);
    x64_mov_ri32(s, RBX, LZ_ALIGN as u32);
    x64_mov_ri32(s, RCX, 4);
    x64_call(s, l_dec_rev);
    x64_pop(s, RBX);
    x64_add_rr(s, false, RAX, RBX);

    x64_bind(s, l_dist_ready);
    x64_mov_rr(s, false, R11, RAX);
    x64_pop(s, RCX);
    x64_jmp(s, l_copy_match);

    // Rep match path.
    let l_not_rep0 = x64_new_label(s);
    let l_not_rep1 = x64_new_label(s);
    let l_is_rep3 = x64_new_label(s);
    let l_rep_long = x64_new_label(s);
    x64_bind(s, l_is_rep);
    x64_rex(s, true, RDX, R10, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, R10, (LZ_IS_REP0 * 2) as i32, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_not_rep0);

    // rep0: check short vs long (pb=0).
    x64_rex(s, true, RDX, R10, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, R10, (LZ_IS_REP0_LNG * 2) as i32, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_rep_long);

    // Short rep0 (1 byte).
    x64_cmp_ri(s, false, R10, 7);
    x64_mov_ri32(s, RAX, 9);
    x64_mov_ri32(s, RDX, 11);
    x64_cmovcc(s, false, CC_AE, RAX, RDX);
    x64_mov_rr(s, false, R10, RAX);
    x64_mov_rr(s, true, RDX, RDI);
    x64_sub_rr(s, true, RDX, R11);
    s.code.append([0x8A, 0x42, 0xFF]); // mov al, [rdx - 1]
    s.code.append([0x88, 0x07]);       // mov [rdi], al
    x64_add_ri(s, true, RDI, 1);
    x64_jmp(s, l_main);

    x64_bind(s, l_not_rep0);
    x64_rex(s, true, RDX, R10, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, R10, (LZ_IS_REP1 * 2) as i32, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_not_rep1);
    x64_mov_rr(s, false, RAX, R14);
    x64_mov_rr(s, false, R14, R11);
    x64_mov_rr(s, false, R11, RAX);
    x64_jmp(s, l_rep_long);

    x64_bind(s, l_not_rep1);
    x64_rex(s, true, RDX, R10, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, R10, (LZ_IS_REP2 * 2) as i32, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_is_rep3);
    x64_mov_rm(s, false, RAX, R15, 14312);
    x64_mov_mr(s, false, R15, 14312, R14);
    x64_mov_rr(s, false, R14, R11);
    x64_mov_rr(s, false, R11, RAX);
    x64_jmp(s, l_rep_long);

    x64_bind(s, l_is_rep3);
    x64_mov_rm(s, false, RAX, R15, 14316);
    x64_mov_rm(s, false, RDX, R15, 14312);
    x64_mov_mr(s, false, R15, 14316, RDX);
    x64_mov_mr(s, false, R15, 14312, R14);
    x64_mov_rr(s, false, R14, R11);
    x64_mov_rr(s, false, R11, RAX);

    x64_bind(s, l_rep_long);
    x64_cmp_ri(s, false, R10, 7);
    x64_mov_ri32(s, RAX, 8);
    x64_mov_ri32(s, RDX, 11);
    x64_cmovcc(s, false, CC_AE, RAX, RDX);
    x64_mov_rr(s, false, R10, RAX);
    x64_mov_ri32(s, RBX, LZ_REP_LEN as u32);
    x64_call(s, l_dec_len);
    x64_mov_rr(s, false, RCX, RAX);

    // Copy RCX bytes from [RDI - R11 - 1] to [RDI].
    x64_bind(s, l_copy_match);
    x64_mov_rr(s, true, RDX, RDI);
    x64_sub_rr(s, true, RDX, R11);
    x64_sub_ri(s, true, RDX, 1);
    let l_cp_lp = x64_new_label(s);
    x64_bind(s, l_cp_lp);
    s.code.append([0x8A, 0x02]); // mov al, [rdx]
    s.code.append([0x88, 0x07]); // mov [rdi], al
    x64_add_ri(s, true, RDX, 1);
    x64_add_ri(s, true, RDI, 1);
    x64_sub_ri(s, false, RCX, 1);
    x64_jcc(s, CC_NE, l_cp_lp);
    x64_jmp(s, l_main);

    // --- Post-decompression ---
    x64_bind(s, l_dec_done);
    // Restore original Linux RSP into RBP for the trampoline.
    x64_mov_rm(s, true, RBP, R15, 14320);

    // A. Shift rodata backwards up to page-aligned ro_vaddr.
    if ro_len > 0 && ro_vaddr > ELF_CODE_VADDR + code_len {
        x64_mov_ri_opt(s, true, RSI, ELF_CODE_VADDR + code_len + ro_len - 1);
        x64_mov_ri_opt(s, true, RDI, ro_vaddr + ro_len - 1);
        x64_mov_ri_opt(s, true, RCX, ro_len);
        s.code.append([0xFD, 0xF3, 0xA4, 0xFC]); // std; rep movsb; cld
    }

    // B. Reverse BCJ filter (E8/E9 + 0F 80..8F) over [0x401000 .. 0x401000 + code_len).
    x64_mov_ri32(s, RDI, ELF_CODE_VADDR as u32);
    x64_xor_rr(s, false, RCX, RCX);
    x64_mov_ri_opt(s, true, RDX, code_len);
    let l_bcj_lp = x64_new_label(s);
    let l_bcj_next1 = x64_new_label(s);
    let l_bcj_e8 = x64_new_label(s);
    let l_bcj_0f = x64_new_label(s);
    let l_bcj_done = x64_new_label(s);
    x64_bind(s, l_bcj_lp);
    x64_lea_disp(s, RAX, RCX, 5);
    x64_cmp_rr(s, true, RAX, RDX);
    x64_jcc(s, CC_A, l_bcj_done);
    s.code.append([0x0F, 0xB6, 0x04, 0x0F]); // movzx eax, byte [rdi + rcx]
    x64_cmp_ri(s, false, RAX, 0xE8);
    x64_jcc(s, CC_E, l_bcj_e8);
    x64_cmp_ri(s, false, RAX, 0xE9);
    x64_jcc(s, CC_E, l_bcj_e8);
    x64_cmp_ri(s, false, RAX, 0x0F);
    x64_jcc(s, CC_E, l_bcj_0f);
    x64_bind(s, l_bcj_next1);
    x64_add_ri(s, true, RCX, 1);
    x64_jmp(s, l_bcj_lp);

    x64_bind(s, l_bcj_e8);
    x64_lea_disp_w(s, false, RAX, RCX, 5);
    s.code.append([0x29, 0x44, 0x0F, 0x01]); // sub [rdi+rcx+1], eax
    x64_add_ri(s, true, RCX, 5);
    x64_jmp(s, l_bcj_lp);

    x64_bind(s, l_bcj_0f);
    x64_lea_disp(s, RAX, RCX, 6);
    x64_cmp_rr(s, true, RAX, RDX);
    x64_jcc(s, CC_A, l_bcj_next1);
    s.code.append([0x0F, 0xB6, 0x44, 0x0F, 0x01]); // movzx eax, byte [rdi+rcx+1]
    x64_sub_ri(s, false, RAX, 0x80);
    x64_cmp_ri(s, false, RAX, 16);
    x64_jcc(s, CC_AE, l_bcj_next1);
    x64_lea_disp_w(s, false, RAX, RCX, 6);
    s.code.append([0x29, 0x44, 0x0F, 0x02]); // sub [rdi+rcx+2], eax
    x64_add_ri(s, true, RCX, 6);
    x64_jmp(s, l_bcj_lp);

    x64_bind(s, l_bcj_done);

    // C. Copy self-unmap trampoline to tramp_vaddr = 0x401000 + code_len.
    s.code.append([0x48, 0x8D, 0x35]);
    s.fixups.push(X64Fixup { pos: s.code.len, label: l_tramp_src, kind: 0 });
    binary::write_i32le(s.code, 0);
    x64_mov_ri_opt(s, true, RDI, tramp_vaddr);
    let tramp_len_imm_pos = s.code.len + 1;
    x64_mov_ri32(s, RCX, 0);
    s.code.append([0xF3, 0xA4]); // rep movsb

    // D. Strict W^X mprotect: .text -> RX (5), .rodata -> R (1).
    x64_mov_ri32(s, RAX, 10);
    x64_mov_ri32(s, RDI, ELF_CODE_VADDR as u32);
    x64_mov_ri_opt(s, true, RSI, ro_vaddr - ELF_CODE_VADDR);
    x64_mov_ri32(s, RDX, 5);
    x64_syscall(s);
    if ro_len > 0 {
        x64_mov_ri32(s, RAX, 10);
        x64_mov_ri_opt(s, true, RDI, ro_vaddr);
        x64_mov_ri_opt(s, true, RSI, align_up(ro_len, 4096));
        x64_mov_ri32(s, RDX, 1);
        x64_syscall(s);
    }
    x64_mov_ri_opt(s, true, RAX, tramp_vaddr);
    s.code.append([0xFF, 0xE0]); // jmp rax

    // --- Subroutines ---
    // Branchless, zero-stack dec_bit(RDX = &probs[idx]) -> EAX = 0|1.
    // Clobbers only EAX, EDX, EBP (preserves RBX, RCX, RDI, R10..R15).
    // Uses exact algebraic identity:
    //   bit=0: p + ((2048 - p) >> 5) == (31*p + 2048) >> 5
    //   bit=1: p - (p >> 5)          == (31*p + 31)   >> 5
    x64_bind(s, l_dec_bit);
    let l_db_ret = x64_new_label(s);
    x64_mov_rr(s, false, RAX, R8);
    x64_shift_imm(s, false, 5, RAX, 11);
    s.code.append([0x0F, 0xB7, 0x2A]); // movzx ebp, word [rdx]
    x64_imul_rr(s, false, RAX, RBP);   // eax = bound
    x64_imul_rri(s, false, RBP, RBP, 31);
    x64_sub_rr(s, false, R8, RAX);     // r8d = range - bound
    x64_sub_rr(s, false, R9, RAX);     // r9d = code - bound; CF = (bit == 0)
    x64_cmovcc(s, false, CC_B, R8, RAX);
    x64_lea_sib_w(s, false, RAX, R9, RAX); // eax = old_code (CF preserved)
    x64_cmovcc(s, false, CC_B, R9, RAX);
    x64_lea_disp_w(s, false, RAX, RBP, 2048);
    x64_lea_disp_w(s, false, RBP, RBP, 31);
    x64_cmovcc(s, false, CC_B, RBP, RAX);
    s.code.append([0x0F, 0x93, 0xC0]); // setae al
    x64_movzx_r8(s, RAX, RAX);
    x64_shift_imm(s, false, 5, RBP, 5);
    s.code.append([0x66, 0x89, 0x2A]); // mov word [rdx], bp
    x64_cmp_ri(s, false, R8, 0x01000000);
    x64_jcc(s, CC_AE, l_db_ret);
    x64_shift_imm(s, false, 4, R8, 8);
    x64_shift_imm(s, false, 4, R9, 8);
    s.code.append([0x0F, 0xB6, 0x16]); // movzx edx, byte [rsi]
    x64_add_ri(s, true, RSI, 1);
    x64_or_rr(s, false, R9, RDX);
    x64_bind(s, l_db_ret);
    x64_ret(s);

    // dec_tree(RBX = base prob idx, ECX = nbits) -> EAX = sym
    x64_bind(s, l_dec_tree);
    let l_dt_lp = x64_new_label(s);
    x64_push(s, RCX);
    x64_mov_ri32(s, RAX, 1);
    x64_bind(s, l_dt_lp);
    x64_lea_sib_w(s, true, RDX, RBX, RAX);
    s.code.append([0x49, 0x8D, 0x14, 0x57]); // lea rdx, [r15 + rdx*2]
    x64_push(s, RAX);
    x64_call(s, l_dec_bit);
    x64_pop(s, RDX);
    x64_lea_sib_scale_w(s, false, RAX, RAX, RDX, 1);
    x64_sub_ri(s, false, RCX, 1);
    x64_jcc(s, CC_NE, l_dt_lp);
    x64_pop(s, RCX);
    x64_mov_ri32(s, RDX, 1);
    x64_shift_cl(s, false, 4, RDX);
    x64_sub_rr(s, false, RAX, RDX);
    x64_ret(s);

    // dec_rev_tree(RBX = base prob idx, ECX = nbits) -> EAX = rev sym
    x64_bind(s, l_dec_rev);
    let l_dr_lp = x64_new_label(s);
    x64_push(s, RCX);
    x64_push_imm32(s, 0); // [rsp+16] = res
    x64_push_imm32(s, 1); // [rsp+8]  = m
    x64_push_imm32(s, 0); // [rsp+0]  = bit_shift
    x64_bind(s, l_dr_lp);
    x64_mov_rm(s, true, RAX, RSP, 8);
    x64_lea_sib_w(s, true, RDX, RBX, RAX);
    s.code.append([0x49, 0x8D, 0x14, 0x57]); // lea rdx, [r15 + rdx*2]
    x64_call(s, l_dec_bit);
    x64_mov_rm(s, true, RDX, RSP, 8);
    x64_lea_sib_scale_w(s, true, RDX, RAX, RDX, 1);
    x64_mov_mr(s, true, RSP, 8, RDX);
    x64_push(s, RCX);
    x64_mov_rm(s, true, RCX, RSP, 8);
    x64_shift_cl(s, false, 4, RAX);
    s.code.append([0x48, 0x09, 0x44, 0x24, 0x18]); // or qword [rsp+24], rax
    x64_add_ri(s, true, RCX, 1);
    x64_mov_mr(s, true, RSP, 8, RCX);
    x64_pop(s, RCX);
    x64_sub_ri(s, false, RCX, 1);
    x64_jcc(s, CC_NE, l_dr_lp);
    x64_pop(s, RDX);
    x64_pop(s, RDX);
    x64_pop(s, RAX);
    x64_pop(s, RCX);
    x64_ret(s);

    // dec_len(RBX = LZ_LEN_CODER | LZ_REP_LEN) -> EAX = len (2..273), pb=0
    x64_bind(s, l_dec_len);
    let l_dl_ge10 = x64_new_label(s);
    let l_dl_ge18 = x64_new_label(s);
    x64_rex(s, true, RDX, RBX, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, RBX, 0, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_dl_ge10);
    x64_add_ri(s, true, RBX, 2);
    x64_mov_ri32(s, RCX, 3);
    x64_call(s, l_dec_tree);
    x64_add_ri(s, false, RAX, 2);
    x64_ret(s);
    x64_bind(s, l_dl_ge10);
    x64_rex(s, true, RDX, RBX, R15);
    s.code.push(0x8D);
    x64_modrm_sib_disp(s, RDX, R15, RBX, 2, 1);
    x64_call(s, l_dec_bit);
    x64_test_rr(s, false, RAX, RAX);
    x64_jcc(s, CC_NE, l_dl_ge18);
    x64_add_ri(s, true, RBX, 10);
    x64_mov_ri32(s, RCX, 3);
    x64_call(s, l_dec_tree);
    x64_add_ri(s, false, RAX, 10);
    x64_ret(s);
    x64_bind(s, l_dl_ge18);
    x64_add_ri(s, true, RBX, 18);
    x64_mov_ri32(s, RCX, 8);
    x64_call(s, l_dec_tree);
    x64_add_ri(s, false, RAX, 18);
    x64_ret(s);

    // --- Self-unmap trampoline template (copied to 0x401000 + code_len, <= 64 B) ---
    x64_bind(s, l_tramp_src);
    let tramp_start = s.code.len;
    x64_mov_ri32(s, RAX, 11); // SYS_munmap
    x64_mov_ri64(s, RDI, stub_vaddr);
    let munmap_len_pos = s.code.len + 1; // mov esi, imm32 -> be <imm32>
    x64_mov_ri32(s, RSI, 0);
    x64_syscall(s);
    x64_xor_rr(s, false, RAX, RAX);
    x64_xor_rr(s, false, RDI, RDI);
    x64_xor_rr(s, false, RSI, RSI);
    x64_mov_rr(s, true, RSP, RBP);
    x64_xor_rr(s, false, RBP, RBP);
    x64_mov_ri64(s, RDX, entry_vaddr);
    s.code.append([0xFF, 0xE2]); // jmp rdx
    let tramp_len = (s.code.len - tramp_start) as u32;

    x64_bind(s, l_payload);

    // Patch tramp_len and stub_map_len now that exact stub length is known.
    let total_file_len: u64 = 120 + (s.code.len as u64) + (comp.len as u64);
    // Count page padding only when constants need their own mapping.
    let ro_off = static_ro_offset(code_len,ro_len,state_bytes == 0);
    var plain_len = ELF_CODE_OFFSET + code_len;
    if ro_len != 0 && ro_off != ELF_PACKED_RO { plain_len = ro_off + ro_len; }
    if total_file_len >= plain_len { return false; }
    let stub_map_len = align_up(total_file_len, 4096);
    s.code[tramp_len_imm_pos] = tramp_len as! u8;
    s.code[tramp_len_imm_pos + 1] = (tramp_len >> 8) as! u8;
    s.code[tramp_len_imm_pos + 2] = (tramp_len >> 16) as! u8;
    s.code[tramp_len_imm_pos + 3] = (tramp_len >> 24) as! u8;
    let sm32 = stub_map_len as! u32;
    s.code[munmap_len_pos] = sm32 as! u8;
    s.code[munmap_len_pos + 1] = (sm32 >> 8) as! u8;
    s.code[munmap_len_pos + 2] = (sm32 >> 16) as! u8;
    s.code[munmap_len_pos + 3] = (sm32 >> 24) as! u8;

    for fx in s.fixups {
        let target = s.labels[fx.label];
        let rel = (target - (fx.pos + 4)) as! u32;
        s.code[fx.pos] = rel as! u8;
        s.code[fx.pos + 1] = (rel >> 8) as! u8;
        s.code[fx.pos + 2] = (rel >> 16) as! u8;
        s.code[fx.pos + 3] = (rel >> 24) as! u8;
    }

    // 3. Emit single-PT_LOAD ELF64 header (64 B) + PHDR (56 B) + stub + compressed payload.
    out.push(0x7F); out.push('E'); out.push('L'); out.push('F');
    out.push(2); out.push(1); out.push(1); out.push(0);
    push_zeros(out, 8);
    binary::write_u16le(out, ET_EXEC);
    binary::write_u16le(out, EM_X86_64);
    binary::write_u32le(out, 1);
    binary::write_u64le(out, stub_vaddr + 120);
    binary::write_u64le(out, 64);
    binary::write_u64le(out, 0);
    binary::write_u32le(out, 0);
    binary::write_u16le(out, 64);
    binary::write_u16le(out, 56);
    binary::write_u16le(out, 1);
    binary::write_u16le(out, 0);
    binary::write_u16le(out, 0);
    binary::write_u16le(out, 0);

    // PHDR 0: PT_LOAD (PF_R | PF_X = 5)
    binary::write_u32le(out, 1);
    binary::write_u32le(out, 5);
    binary::write_u64le(out, 0);
    binary::write_u64le(out, stub_vaddr);
    binary::write_u64le(out, stub_vaddr);
    binary::write_u64le(out, total_file_len);
    binary::write_u64le(out, total_file_len);
    binary::write_u64le(out, 4096);

    out.append(s.code);
    out.append(comp);
    return true;
}
