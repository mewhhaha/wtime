namespace waot;

import std;
import binary;
import aot.elf;
import aot.x64_asm;

// Standard LZMA1 (lc=3, lp=0, pb=0) probability table offsets (7,151 u16s = 14,302 B) for x86-64.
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

// 4-byte-aligned LZMA1 (lc=1, lp=2, pb=2) probability table offsets (7,319 u16s = 14,638 B) for AArch64.
const LZ2_IS_MATCH: i64    = 0;     // 12 * 4 = 48
const LZ2_IS_REP: i64      = 48;    // 12
const LZ2_IS_REP0: i64     = 60;    // 12
const LZ2_IS_REP1: i64     = 72;    // 12
const LZ2_IS_REP2: i64     = 84;    // 12
const LZ2_IS_REP0_LNG: i64 = 96;    // 12 * 4 = 48
const LZ2_POS_SLOT: i64    = 144;   // 4 * 64 = 256
const LZ2_SPEC_POS: i64    = 400;   // 115
const LZ2_ALIGN: i64       = 515;   // 16
const LZ2_LEN_CODER: i64   = 531;   // 2 + 32 + 32 + 256 = 322
const LZ2_REP_LEN: i64     = 853;   // 322
const LZ2_LITERAL: i64     = 1175;  // 8 * 768 = 6144
const LZ2_PROBS_TOTAL: i64 = 7319;

// Fixed-point bit prices (16 = 1.0 bit): round(-log2((i*16 + 8) / 2048) * 16).
const LZ_PROB_PRICES: i32[128] = [
    128, 103,  91,  83,  77,  73,  69,  65,  63,  60,  58,  56,  54,  52,  50,  49,
     47,  46,  45,  43,  42,  41,  40,  39,  38,  37,  36,  35,  35,  34,  33,  32,
     32,  31,  30,  30,  29,  28,  28,  27,  27,  26,  25,  25,  24,  24,  23,  23,
     22,  22,  21,  21,  21,  20,  20,  19,  19,  18,  18,  18,  17,  17,  17,  16,
     16,  15,  15,  15,  14,  14,  14,  13,  13,  13,  12,  12,  12,  12,  11,  11,
     11,  10,  10,  10,  10,   9,   9,   9,   9,   8,   8,   8,   7,   7,   7,   7,
      7,   6,   6,   6,   6,   5,   5,   5,   5,   4,   4,   4,   4,   4,   3,   3,
      3,   3,   3,   2,   2,   2,   2,   2,   1,   1,   1,   1,   1,   0,   0,   0,
];

struct LzmaCfg {
    pb2: bool = false,
    pos_mask: i64 = 0,
    pos_shift: u64 = 0,
    n_ps: i64 = 1,
    is_match: i64 = LZ_IS_MATCH,
    is_rep: i64 = LZ_IS_REP,
    is_rep0: i64 = LZ_IS_REP0,
    is_rep1: i64 = LZ_IS_REP1,
    is_rep2: i64 = LZ_IS_REP2,
    is_rep0_lng: i64 = LZ_IS_REP0_LNG,
    pos_slot: i64 = LZ_POS_SLOT,
    spec_pos: i64 = LZ_SPEC_POS,
    align: i64 = LZ_ALIGN,
    len_coder: i64 = LZ_LEN_CODER,
    rep_len: i64 = LZ_REP_LEN,
    len_mid_off: i64 = 10,
    len_hi_off: i64 = 18,
    literal: i64 = LZ_LITERAL,
    total_probs: i64 = LZ_PROBS_TOTAL,
}

fn lz_make_cfg(pb2: bool) -> LzmaCfg {
    if !pb2 { return LzmaCfg {}; }
    return LzmaCfg {
        pb2: true,
        pos_mask: 3,
        pos_shift: 2,
        n_ps: 4,
        is_match: LZ2_IS_MATCH,
        is_rep: LZ2_IS_REP,
        is_rep0: LZ2_IS_REP0,
        is_rep1: LZ2_IS_REP1,
        is_rep2: LZ2_IS_REP2,
        is_rep0_lng: LZ2_IS_REP0_LNG,
        pos_slot: LZ2_POS_SLOT,
        spec_pos: LZ2_SPEC_POS,
        align: LZ2_ALIGN,
        len_coder: LZ2_LEN_CODER,
        rep_len: LZ2_REP_LEN,
        len_mid_off: 34,
        len_hi_off: 66,
        literal: LZ2_LITERAL,
        total_probs: LZ2_PROBS_TOTAL,
    };
}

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
    state: i64 = 0,
    reps: u32[4] = [0, 0, 0, 0],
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

fn lz_enc_len(e: LzmaEncoder&, cfg: const LzmaCfg&, out: u8[>..]&, base: i64, ps: i64, len: i64) {
    let l = len - 2;
    if l < 8 {
        lz_bit(e, out, base, 0);
        lz_tree(e, out, base + 2 + ps * 8, 3, l as u32);
    } else if l < 16 {
        lz_bit(e, out, base, 1);
        lz_bit(e, out, base + 1, 0);
        lz_tree(e, out, base + cfg.len_mid_off + ps * 8, 3, (l - 8) as u32);
    } else {
        lz_bit(e, out, base, 1);
        lz_bit(e, out, base + 1, 1);
        lz_tree(e, out, base + cfg.len_hi_off, 8, (l - 16) as u32);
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

fn lz_enc_dist(e: LzmaEncoder&, cfg: const LzmaCfg&, out: u8[>..]&, len: i64, dist: u32) {
    let lctx = if len - 2 > 3 { 3 } else { len - 2 };
    let slot = lz_pos_slot(dist);
    lz_tree(e, out, cfg.pos_slot + lctx * 64, 6, slot as u32);
    if slot >= 4 {
        let fb = (slot >> 1) - 1;
        let base = ((2 | ((slot as u32) & 1)) << (fb as u32));
        let rem = dist - base;
        if slot < 14 {
            lz_rev_tree(e, out, cfg.spec_pos + (base as i64) - slot, fb, rem);
        } else {
            lz_direct(e, out, rem >> 4, fb - 4);
            lz_rev_tree(e, out, cfg.align, 4, rem & 15);
        }
    }
}

fn lz_bp0(p: u16) -> i32 { LZ_PROB_PRICES[(p as i64) >> 4] }
fn lz_bp1(p: u16) -> i32 { LZ_PROB_PRICES[(2047 - (p as i64)) >> 4] }
fn lz_bp(p: u16, bit: u32) -> i32 {
    if bit == 0 { LZ_PROB_PRICES[(p as i64) >> 4] } else { LZ_PROB_PRICES[(2047 - (p as i64)) >> 4] }
}

fn lz_rev_tree_price(probs: const u16[:], base: i64, nbits: i64, sym_in: u32) -> i32 {
    var pr: i32 = 0;
    var m: i64 = 1;
    var sym = sym_in;
    for _ in 0..nbits {
        let bit = sym & 1;
        pr += lz_bp(probs[base + m], bit);
        m = (m << 1) | (bit as i64);
        sym >>= 1;
    }
    return pr;
}

struct LzmaPrices {
    len_p: i32[1088] = [0; 1088],     // 4 * 272
    rep_len_p: i32[1088] = [0; 1088], // 4 * 272
    slot_p: i32[256] = [0; 256],      // 4 * 64
    dist_p: i32[512] = [0; 512],      // 4 * 128
    align_p: i32[16] = [0; 16],
    tree_tmp: i32[256] = [0; 256],
}

fn lz_fill_len_prices(probs: const u16[:], cfg: const LzmaCfg&, base: i64, dst: i32[1088]&, tmp: i32[256]&) {
    let a0 = lz_bp0(probs[base]);
    let a1 = lz_bp1(probs[base]);
    let b0 = a1 + lz_bp0(probs[base + 1]);
    let b1 = a1 + lz_bp1(probs[base + 1]);
    // Compute 8-bit high tree prices once via top-down BFS.
    tmp[1] = b1;
    let hi_base = base + cfg.len_hi_off;
    for m in 1..128 {
        let p = probs[hi_base + m];
        tmp[m << 1] = tmp[m] + lz_bp0(p);
        tmp[(m << 1) | 1] = tmp[m] + lz_bp1(p);
    }
    for ps in 0..cfg.n_ps {
        let row = ps * 272;
        let lo_base = base + 2 + ps * 8;
        let mi_base = base + cfg.len_mid_off + ps * 8;
        for l in 0..8 {
            var m: i64 = 1;
            var pr = a0;
            var b = 2;
            while b >= 0 {
                let bit = ((l as u32) >> (b as u32)) & 1;
                pr += lz_bp(probs[lo_base + m], bit);
                m = (m << 1) | (bit as i64);
                b -= 1;
            }
            dst[row + l] = pr;
        }
        for l in 0..8 {
            var m: i64 = 1;
            var pr = b0;
            var b = 2;
            while b >= 0 {
                let bit = ((l as u32) >> (b as u32)) & 1;
                pr += lz_bp(probs[mi_base + m], bit);
                m = (m << 1) | (bit as i64);
                b -= 1;
            }
            dst[row + 8 + l] = pr;
        }
        for l in 0..256 {
            let m = 128 + (l >> 1);
            let p = probs[hi_base + m];
            dst[row + 16 + l] = tmp[m] + (if (l & 1) == 0 { lz_bp0(p) } else { lz_bp1(p) });
        }
    }
}

fn lz_refresh_prices(e: const LzmaEncoder&, cfg: const LzmaCfg&, pr: LzmaPrices&) {
    lz_fill_len_prices(e.probs, cfg, cfg.len_coder, pr.len_p, pr.tree_tmp);
    lz_fill_len_prices(e.probs, cfg, cfg.rep_len, pr.rep_len_p, pr.tree_tmp);
    for a in 0..16 {
        pr.align_p[a] = lz_rev_tree_price(e.probs, cfg.align, 4, a as u32);
    }
    for lctx in 0..4 {
        let sbase = cfg.pos_slot + lctx * 64;
        pr.tree_tmp[1] = 0;
        for m in 1..32 {
            let p = e.probs[sbase + m];
            pr.tree_tmp[m << 1] = pr.tree_tmp[m] + lz_bp0(p);
            pr.tree_tmp[(m << 1) | 1] = pr.tree_tmp[m] + lz_bp1(p);
        }
        let srow = lctx * 64;
        for s in 0..64 {
            let m = 32 + (s >> 1);
            let p = e.probs[sbase + m];
            pr.slot_p[srow + s] = pr.tree_tmp[m] + (if (s & 1) == 0 { lz_bp0(p) } else { lz_bp1(p) });
        }
        let drow = lctx * 128;
        for d in 0..4 {
            pr.dist_p[drow + d] = pr.slot_p[srow + d];
        }
        for d in 4..128 {
            let slot = lz_pos_slot(d as u32);
            let fb = (slot >> 1) - 1;
            let base = ((2 | ((slot as u32) & 1)) << (fb as u32));
            let rem = (d as u32) - base;
            pr.dist_p[drow + d] = pr.slot_p[srow + slot] + lz_rev_tree_price(e.probs, cfg.spec_pos + (base as i64) - slot, fb, rem);
        }
    }
}

fn lz_dist_price(pr: const LzmaPrices&, len: i64, dist: u32) -> i32 {
    let lctx = if len - 2 > 3 { 3 } else { len - 2 };
    if dist < 128 { return pr.dist_p[lctx * 128 + (dist as i64)]; }
    let slot = lz_pos_slot(dist);
    let fb = (slot >> 1) - 1;
    return pr.slot_p[lctx * 64 + slot] + (((fb - 4) << 4) as! i32) + pr.align_p[(dist & 15) as i64];
}

fn lz_lit_price(probs: const u16[:], cfg: const LzmaCfg&, pos: i64, prev_b: u8, cur_b: u32, st: i64, match_b: u32) -> i32 {
    let lit_ctx = if cfg.pb2 { ((pos & 3) << 1) | ((prev_b >> 7) as i64) } else { (prev_b >> 5) as i64 };
    let lit_base = cfg.literal + lit_ctx * 768;
    var pr: i32 = 0;
    var sym: i64 = 1;
    if st >= 7 {
        var mb = match_b;
        var i: i64 = 7;
        while i >= 0 {
            let mbit = (mb >> 7) & 1;
            mb = (mb << 1) & 0xFF;
            let bit = (cur_b >> (i as u32)) & 1;
            pr += lz_bp(probs[lit_base + (((1 + mbit) << 8) as i64) + sym], bit);
            sym = (sym << 1) | (bit as i64);
            if mbit != bit {
                var j = i - 1;
                while j >= 0 {
                    let b2 = (cur_b >> (j as u32)) & 1;
                    pr += lz_bp(probs[lit_base + sym], b2);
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
            pr += lz_bp(probs[lit_base + sym], bit);
            sym = (sym << 1) | (bit as i64);
            i -= 1;
        }
    }
    return pr;
}

fn lz_emit_token(e: LzmaEncoder&, cfg: const LzmaCfg&, out: u8[>..]&, src: const u8[:], pos: i64, len: i64, back: i64) {
    let ps = pos & cfg.pos_mask;
    let st_ps = (e.state << cfg.pos_shift) | ps;
    if back < 0 {
        lz_bit(e, out, cfg.is_match + st_ps, 0);
        let prev_b: u8 = if pos > 0 { src[pos - 1] } else { 0 };
        let lit_ctx = if cfg.pb2 { ((pos & 3) << 1) | ((prev_b >> 7) as i64) } else { (prev_b >> 5) as i64 };
        let lit_base = cfg.literal + lit_ctx * 768;
        let cur_b = src[pos] as u32;
        var sym: i64 = 1;
        if e.state >= 7 {
            var mb = src[pos - (e.reps[0] as i64) - 1] as u32;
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
        e.state = if e.state < 4 { 0 } else if e.state < 10 { e.state - 3 } else { e.state - 6 };
    } else if back == 0 && len == 1 {
        lz_bit(e, out, cfg.is_match + st_ps, 1);
        lz_bit(e, out, cfg.is_rep + e.state, 1);
        lz_bit(e, out, cfg.is_rep0 + e.state, 0);
        lz_bit(e, out, cfg.is_rep0_lng + st_ps, 0);
        e.state = if e.state < 7 { 9 } else { 11 };
    } else if back < 4 {
        lz_bit(e, out, cfg.is_match + st_ps, 1);
        lz_bit(e, out, cfg.is_rep + e.state, 1);
        if back == 0 {
            lz_bit(e, out, cfg.is_rep0 + e.state, 0);
            lz_bit(e, out, cfg.is_rep0_lng + st_ps, 1);
        } else {
            lz_bit(e, out, cfg.is_rep0 + e.state, 1);
            if back == 1 {
                lz_bit(e, out, cfg.is_rep1 + e.state, 0);
                let d = e.reps[1]; e.reps[1] = e.reps[0]; e.reps[0] = d;
            } else {
                lz_bit(e, out, cfg.is_rep1 + e.state, 1);
                if back == 2 {
                    lz_bit(e, out, cfg.is_rep2 + e.state, 0);
                    let d = e.reps[2]; e.reps[2] = e.reps[1]; e.reps[1] = e.reps[0]; e.reps[0] = d;
                } else {
                    lz_bit(e, out, cfg.is_rep2 + e.state, 1);
                    let d = e.reps[3]; e.reps[3] = e.reps[2]; e.reps[2] = e.reps[1]; e.reps[1] = e.reps[0]; e.reps[0] = d;
                }
            }
        }
        lz_enc_len(e, cfg, out, cfg.rep_len, ps, len);
        e.state = if e.state < 7 { 8 } else { 11 };
    } else {
        let dist = (back - 4) as u32;
        lz_bit(e, out, cfg.is_match + st_ps, 1);
        lz_bit(e, out, cfg.is_rep + e.state, 0);
        lz_enc_len(e, cfg, out, cfg.len_coder, ps, len);
        lz_enc_dist(e, cfg, out, len, dist);
        e.reps[3] = e.reps[2]; e.reps[2] = e.reps[1]; e.reps[1] = e.reps[0]; e.reps[0] = dist;
        e.state = if e.state < 7 { 7 } else { 10 };
    }
}

fn lz_h2(src: const u8[:], p: i64) -> i64 {
    ((src[p] as i64) | ((src[p + 1] as i64) << 8))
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

struct LzOptNode {
    price: i32 = 0x3FFFFFFF,
    pos_prev: i32 = 0,
    back_prev: i32 = -1,
    state: i32 = 0,
    r0: u32 = 0,
    r1: u32 = 0,
    r2: u32 = 0,
    r3: u32 = 0,
}

// Pure-Goose LZMA1 encoder supporting x64 (lc=3,lp=0,pb=0) and AArch64 (lc=1,lp=2,pb=2).
// Default mode uses price-guided lazy-1 matching (8 MiB window); high_ratio uses forward DP optimal parsing.
fn x64_lzma_encode(src: const u8[:], out: u8[>..]&, high_ratio: bool = false, pb2: bool = false) {
    let n = src.len;
    let cfg = lz_make_cfg(pb2);
    var e = LzmaEncoder {};
    e.probs.resize(cfg.total_probs, 1024);

    let max_win: i64 = 1 << 23; // 8 MiB dictionary
    let wsize: i64 = if n < max_win {
        var s: i64 = 65536;
        while s < n { s <<= 1; }
        s
    } else { max_win };
    let wmask = wsize - 1;
    let h4_bits: u32 = if high_ratio {
        if n < 524288 { 18 } else { 20 }
    } else {
        if n < 524288 { 17 } else { 19 }
    };
    let h4_size: i64 = (1 as i64) << (h4_bits as u64);
    let h4_shift: u32 = 32 - h4_bits;
    let max_chain: i64 = if high_ratio { 48 } else { 12 };
    let ins_skip: i64 = if high_ratio { 128 } else { 48 };

    var head4: i32[>..] = [];
    head4.resize(h4_size, -1);
    var head3a: i32[>..] = [];
    head3a.resize(65536, -1);
    var head3b: i32[>..] = [];
    var head2: i32[>..] = [];
    if high_ratio {
        head3b.resize(65536, -1);
        head2.resize(65536, -1);
    }
    var prev: i32[>..] = [];
    prev.resize(wsize, -1);

    var pr = LzmaPrices {};
    lz_refresh_prices(e, cfg, pr);

    var pos: i64 = 0;
    var ins_pos: i64 = 0;
    var next_refresh: i64 = 1024;

    if high_ratio {
        const OPT_MAX: i64 = 512;
        const OPT_BUF: i64 = 800;
        var dp: LzOptNode[>..] = [];
        dp.resize(OPT_BUF, LzOptNode {});
        var mlens: i64[276] = [0; 276];
        var mdists: u32[276] = [0; 276];
        var bt_len: i32[800] = [0; 800];
        var bt_back: i32[800] = [0; 800];

        while pos < n {
            if pos >= next_refresh {
                lz_refresh_prices(e, cfg, pr);
                next_refresh = pos + 1024;
            }
            if ins_pos < pos {
                if pos - ins_pos > ins_skip {
                    ins_pos = pos - 8;
                }
                while ins_pos < pos {
                    if ins_pos + 2 <= n { head2[lz_h2(src, ins_pos)] = ins_pos as! i32; }
                    if ins_pos + 3 <= n {
                        let k3 = lz_h3(src, ins_pos);
                        head3b[k3] = head3a[k3];
                        head3a[k3] = ins_pos as! i32;
                    }
                    if ins_pos + 4 <= n {
                        let k4 = ((binary::u32le(src, ins_pos) * 0x9E3779B1) >> h4_shift) as i64;
                        prev[ins_pos & wmask] = head4[k4];
                        head4[k4] = ins_pos as! i32;
                    }
                    ins_pos += 1;
                }
            }

            let base_pos = pos;
            dp[0].price = 0;
            dp[0].pos_prev = -1;
            dp[0].back_prev = -1;
            dp[0].state = e.state as! i32;
            dp[0].r0 = e.reps[0];
            dp[0].r1 = e.reps[1];
            dp[0].r2 = e.reps[2];
            dp[0].r3 = e.reps[3];

            var dp_init: i64 = 1;
            var cur: i64 = 0;
            var cur_end: i64 = 0;
            var fast_len: i64 = 0;
            var fast_back: i64 = -1;

            loop {
                let p = base_pos + cur;
                if p >= n || cur >= OPT_MAX || (cur > 0 && cur == cur_end) { break; }

                // Lazily reconstruct exact (state, reps[0..3]) for cur > 0 from its winning predecessor.
                if cur > 0 {
                    let pv = dp[cur].pos_prev as i64;
                    let bk = dp[cur].back_prev as i64;
                    let tlen = cur - pv;
                    let pst = dp[pv].state as i64;
                    var r0 = dp[pv].r0;
                    var r1 = dp[pv].r1;
                    var r2 = dp[pv].r2;
                    var r3 = dp[pv].r3;
                    var nst: i64 = 0;
                    if bk < 0 {
                        nst = if pst < 4 { 0 } else if pst < 10 { pst - 3 } else { pst - 6 };
                    } else if bk == 0 && tlen == 1 {
                        nst = if pst < 7 { 9 } else { 11 };
                    } else if bk < 4 {
                        nst = if pst < 7 { 8 } else { 11 };
                        if bk == 1 { let t = r1; r1 = r0; r0 = t; }
                        else if bk == 2 { let t = r2; r2 = r1; r1 = r0; r0 = t; }
                        else if bk == 3 { let t = r3; r3 = r2; r2 = r1; r1 = r0; r0 = t; }
                    } else {
                        nst = if pst < 7 { 7 } else { 10 };
                        r3 = r2; r2 = r1; r1 = r0; r0 = (bk - 4) as u32;
                    }
                    dp[cur].state = nst as! i32;
                    dp[cur].r0 = r0; dp[cur].r1 = r1; dp[cur].r2 = r2; dp[cur].r3 = r3;
                }

                let cur_price = dp[cur].price;
                let st = dp[cur].state as i64;
                let reps_c: u32[4] = [dp[cur].r0, dp[cur].r1, dp[cur].r2, dp[cur].r3];
                let ps = p & cfg.pos_mask;
                let st_ps = (st << cfg.pos_shift) | ps;
                let rem_n = n - p;
                var max_avail = OPT_BUF - 1 - cur;
                if max_avail > 273 { max_avail = 273; }
                if max_avail > rem_n { max_avail = rem_n; }

                // Collect candidate normal matches at p and insert p into hash tables.
                var mcount: i64 = 0;
                var max_ml: i64 = 1;
                if p + 2 <= n {
                    let k2 = lz_h2(src, p);
                    let c2 = head2[k2] as i64;
                    head2[k2] = p as! i32;
                    if c2 >= 0 && p - c2 <= 256 && src[c2] == src[p] && src[c2 + 1] == src[p + 1] {
                        let l = lz_match_len_from(src, n, p, c2, 2);
                        mlens[0] = l;
                        mdists[0] = (p - c2 - 1) as u32;
                        mcount = 1;
                        max_ml = l;
                    }
                }
                if p + 3 <= n {
                    let k3 = lz_h3(src, p);
                    let c3a = head3a[k3] as i64;
                    let c3b = head3b[k3] as i64;
                    head3b[k3] = head3a[k3];
                    head3a[k3] = p as! i32;
                    if c3a >= 0 && p - c3a <= 32768 && src[c3a] == src[p] && src[c3a + 1] == src[p + 1] && src[c3a + 2] == src[p + 2] {
                        let l = lz_match_len_from(src, n, p, c3a, 3);
                        if l > max_ml {
                            mlens[mcount] = l; mdists[mcount] = (p - c3a - 1) as u32;
                            mcount += 1; max_ml = l;
                        }
                    }
                    if c3b >= 0 && p - c3b <= 32768 && max_ml < 64 && src[c3b] == src[p] && src[c3b + 1] == src[p + 1] && src[c3b + 2] == src[p + 2] {
                        let l = lz_match_len_from(src, n, p, c3b, 3);
                        if l > max_ml {
                            mlens[mcount] = l; mdists[mcount] = (p - c3b - 1) as u32;
                            mcount += 1; max_ml = l;
                        }
                    }
                }
                if p + 4 <= n {
                    let p_u32 = binary::u32le(src, p);
                    let k4 = ((p_u32 * 0x9E3779B1) >> h4_shift) as i64;
                    var ch = head4[k4] as i64;
                    prev[p & wmask] = head4[k4];
                    head4[k4] = p as! i32;
                    var steps = max_chain;
                    let stop_len: i64 = 128;
                    while ch >= 0 && steps > 0 && max_ml < stop_len {
                        steps -= 1;
                        let dist = p - ch;
                        if dist > wmask { break; }
                        if (max_ml < 4 || (p + max_ml < n && src[ch + max_ml] == src[p + max_ml] && src[ch + max_ml - 1] == src[p + max_ml - 1]))
                            && binary::u32le(src, ch) == p_u32 {
                            let l = lz_match_len_from(src, n, p, ch, 4);
                            if l > max_ml {
                                mlens[mcount] = l;
                                mdists[mcount] = (dist - 1) as u32;
                                mcount += 1;
                                max_ml = l;
                            }
                        }
                        let nxt = prev[ch & wmask] as i64;
                        if nxt >= ch { break; }
                        ch = nxt;
                    }
                }
                ins_pos = p + 1;

                // Check all 4 rep lengths.
                var rep_lens: i64[4] = [0, 0, 0, 0];
                var best_rl: i64 = 0;
                var best_ri: i64 = -1;
                for r in 0..4 {
                    let d = (reps_c[r] as i64) + 1;
                    if d <= p && src[p - d] == src[p] {
                        let l = lz_match_len_from(src, n, p, p - d, 1);
                        rep_lens[r] = l;
                        if l > best_rl { best_rl = l; best_ri = r; }
                    }
                }

                // Fast-skip very long matches at block start (zero quality loss, big speedup).
                if cur == 0 {
                    if best_rl >= 128 {
                        fast_len = best_rl; fast_back = best_ri; break;
                    }
                    if max_ml >= 128 {
                        fast_len = mlens[mcount - 1]; fast_back = 4 + (mdists[mcount - 1] as i64); break;
                    }
                }

                let p_match0 = cur_price + lz_bp0(e.probs[cfg.is_match + st_ps]);
                let p_match1 = cur_price + lz_bp1(e.probs[cfg.is_match + st_ps]);
                let p_rep0_flag = p_match1 + lz_bp0(e.probs[cfg.is_rep + st]);
                let p_rep1_flag = p_match1 + lz_bp1(e.probs[cfg.is_rep + st]);

                // 1. Literal transition: cur -> cur + 1
                {
                    let t = cur + 1;
                    while dp_init <= t { dp[dp_init].price = 0x3FFFFFFF; dp_init += 1; }
                    let prev_b: u8 = if p > 0 { src[p - 1] } else { 0 };
                    let match_b: u32 = if st >= 7 && (reps_c[0] as i64) < p { src[p - (reps_c[0] as i64) - 1] as u32 } else { 0 };
                    let lpr = p_match0 + lz_lit_price(e.probs, cfg, p, prev_b, src[p] as u32, st, match_b);
                    if lpr < dp[t].price {
                        dp[t].price = lpr;
                        dp[t].pos_prev = cur as! i32;
                        dp[t].back_prev = -1;
                    }
                    if t > cur_end { cur_end = t; }
                }

                // 2. Short rep0 transition: cur -> cur + 1
                if rep_lens[0] >= 1 {
                    let t = cur + 1;
                    let sr_pr = p_rep1_flag + lz_bp0(e.probs[cfg.is_rep0 + st]) + lz_bp0(e.probs[cfg.is_rep0_lng + st_ps]);
                    if sr_pr < dp[t].price {
                        dp[t].price = sr_pr;
                        dp[t].pos_prev = cur as! i32;
                        dp[t].back_prev = 0;
                    }
                }

                // 3. Long rep transitions (reps 0..3)
                let rep_len_row = ps * 272;
                let p_r0_0 = p_rep1_flag + lz_bp0(e.probs[cfg.is_rep0 + st]);
                let p_r0_1 = p_rep1_flag + lz_bp1(e.probs[cfg.is_rep0 + st]);
                let p_r1_1 = p_r0_1 + lz_bp1(e.probs[cfg.is_rep1 + st]);
                for r in 0..4 {
                    var rl = rep_lens[r];
                    if rl < 2 { continue; }
                    if rl > max_avail { rl = max_avail; }
                    let hdr = if r == 0 {
                        p_r0_0 + lz_bp1(e.probs[cfg.is_rep0_lng + st_ps])
                    } else if r == 1 {
                        p_r0_1 + lz_bp0(e.probs[cfg.is_rep1 + st])
                    } else if r == 2 {
                        p_r1_1 + lz_bp0(e.probs[cfg.is_rep2 + st])
                    } else {
                        p_r1_1 + lz_bp1(e.probs[cfg.is_rep2 + st])
                    };
                    let t_hi = cur + rl;
                    while dp_init <= t_hi { dp[dp_init].price = 0x3FFFFFFF; dp_init += 1; }
                    if t_hi > cur_end { cur_end = t_hi; }
                    for l in 2..(rl + 1) {
                        let rpr = hdr + pr.rep_len_p[rep_len_row + l - 2];
                        let t = cur + l;
                        if rpr < dp[t].price {
                            dp[t].price = rpr;
                            dp[t].pos_prev = cur as! i32;
                            dp[t].back_prev = r as! i32;
                        }
                    }
                }

                // 4. Normal match transitions
                if mcount > 0 {
                    let len_row = ps * 272;
                    var prev_l: i64 = 1;
                    for mi in 0..mcount {
                        var ml = mlens[mi];
                        if ml > max_avail { ml = max_avail; }
                        if ml <= prev_l { continue; }
                        let md = mdists[mi];
                        let bk = (4 + (md as i64)) as! i32;
                        let t_hi = cur + ml;
                        while dp_init <= t_hi { dp[dp_init].price = 0x3FFFFFFF; dp_init += 1; }
                        if t_hi > cur_end { cur_end = t_hi; }
                        var l = prev_l + 1;
                        while l <= ml {
                            let mpr = p_rep0_flag + pr.len_p[len_row + l - 2] + lz_dist_price(pr, l, md);
                            let t = cur + l;
                            if mpr < dp[t].price {
                                dp[t].price = mpr;
                                dp[t].pos_prev = cur as! i32;
                                dp[t].back_prev = bk;
                            }
                            l += 1;
                        }
                        prev_l = ml;
                    }
                }

                cur += 1;
            }

            if fast_len > 0 {
                lz_emit_token(e, cfg, out, src, pos, fast_len, fast_back);
                pos += fast_len;
            } else {
                // Backtrack optimal path from cur down to 0 and emit tokens forward.
                var bt_cnt: i64 = 0;
                var k = cur;
                while k > 0 {
                    let pv = dp[k].pos_prev as i64;
                    bt_len[bt_cnt] = (k - pv) as! i32;
                    bt_back[bt_cnt] = dp[k].back_prev;
                    bt_cnt += 1;
                    k = pv;
                }
                var bi = bt_cnt - 1;
                while bi >= 0 {
                    let tl = bt_len[bi] as i64;
                    let tb = bt_back[bi] as i64;
                    lz_emit_token(e, cfg, out, src, pos, tl, tb);
                    pos += tl;
                    bi -= 1;
                }
            }
        }
        for _ in 0..5 { lz_shift_low(e, out); }
        return;
    }

    // Fast price-guided lazy-1 mode (default --compress): 8 MiB window, head3 + head4, exact bit prices.
    while pos < n {
        if pos >= next_refresh {
            lz_refresh_prices(e, cfg, pr);
            next_refresh = pos + 1024;
        }
        if ins_pos < pos {
            if pos - ins_pos > ins_skip {
                if ins_pos + 5 <= pos && ins_pos + 4 <= n {
                    let ka = ((binary::u32le(src, ins_pos) * 0x9E3779B1) >> h4_shift) as i64;
                    prev[ins_pos & wmask] = head4[ka];
                    head4[ka] = ins_pos as! i32;
                }
                ins_pos = pos - 3;
            }
            while ins_pos < pos {
                if ins_pos + 3 <= n { head3a[lz_h3(src, ins_pos)] = ins_pos as! i32; }
                if ins_pos + 4 <= n {
                    let k4 = ((binary::u32le(src, ins_pos) * 0x9E3779B1) >> h4_shift) as i64;
                    prev[ins_pos & wmask] = head4[k4];
                    head4[k4] = ins_pos as! i32;
                }
                ins_pos += 1;
            }
        }

        let ps = pos & cfg.pos_mask;
        let st = e.state;
        let st_ps = (st << cfg.pos_shift) | ps;
        let len_row = ps * 272;
        let prev_b: u8 = if pos > 0 { src[pos - 1] } else { 0 };
        let match_b: u32 = if st >= 7 && (e.reps[0] as i64) < pos { src[pos - (e.reps[0] as i64) - 1] as u32 } else { 0 };
        let lit_cost = lz_bp0(e.probs[cfg.is_match + st_ps]) + lz_lit_price(e.probs, cfg, pos, prev_b, src[pos] as u32, st, match_b);
        let p_m1 = lz_bp1(e.probs[cfg.is_match + st_ps]);
        let p_m_hdr = p_m1 + lz_bp0(e.probs[cfg.is_rep + st]);
        let p_r_base = p_m1 + lz_bp1(e.probs[cfg.is_rep + st]);

        var best_len: i64 = 1;
        var best_back: i64 = -1;
        // Savings in fixed-point bits vs emitting literals (~112 = 7 bits/byte baseline for multi-byte tokens).
        var best_gain: i32 = 0;

        // Check short rep0 (len 1).
        let rep0_d = (e.reps[0] as i64) + 1;
        if rep0_d <= pos && src[pos - rep0_d] == src[pos] {
            let sr_cost = p_r_base + lz_bp0(e.probs[cfg.is_rep0 + st]) + lz_bp0(e.probs[cfg.is_rep0_lng + st_ps]);
            if sr_cost < lit_cost {
                best_back = 0;
                best_gain = lit_cost - sr_cost;
            }
        }

        // 1. Check all 4 rep distances.
        let p_r0_0 = p_r_base + lz_bp0(e.probs[cfg.is_rep0 + st]);
        let p_r0_1 = p_r_base + lz_bp1(e.probs[cfg.is_rep0 + st]);
        let p_r1_1 = p_r0_1 + lz_bp1(e.probs[cfg.is_rep1 + st]);
        for r in 0..4 {
            let d = (e.reps[r] as i64) + 1;
            if d <= pos && src[pos - d] == src[pos] {
                let l = lz_match_len_from(src, n, pos, pos - d, 1);
                if l >= 2 {
                    let hdr = if r == 0 { p_r0_0 + lz_bp1(e.probs[cfg.is_rep0_lng + st_ps]) }
                        else if r == 1 { p_r0_1 + lz_bp0(e.probs[cfg.is_rep1 + st]) }
                        else if r == 2 { p_r1_1 + lz_bp0(e.probs[cfg.is_rep2 + st]) }
                        else { p_r1_1 + lz_bp1(e.probs[cfg.is_rep2 + st]) };
                    let cost = hdr + pr.rep_len_p[len_row + l - 2];
                    let gain = (l as! i32) * 112 - cost;
                    if gain > best_gain {
                        best_gain = gain;
                        best_len = l;
                        best_back = r;
                    }
                    if l >= 64 { break; }
                }
            }
        }

        // 2. Check 3-byte hash and 4-byte hash chain.
        var pos_u32: u32 = 0;
        var pos_h4: i64 = 0;
        if pos + 4 <= n {
            pos_u32 = binary::u32le(src, pos);
            pos_h4 = ((pos_u32 * 0x9E3779B1) >> h4_shift) as i64;
        }
        if best_len < 64 && pos + 3 <= n {
            let c3 = head3a[lz_h3(src, pos)] as i64;
            if c3 >= 0 && pos - c3 <= 32768 && src[c3] == src[pos] && src[c3 + 1] == src[pos + 1] && src[c3 + 2] == src[pos + 2] {
                let l = lz_match_len_from(src, n, pos, c3, 3);
                let dist = (pos - c3 - 1) as u32;
                let cost = p_m_hdr + pr.len_p[len_row + l - 2] + lz_dist_price(pr, l, dist);
                let gain = (l as! i32) * 112 - cost;
                if gain > best_gain {
                    best_gain = gain;
                    best_len = l;
                    best_back = 4 + (dist as i64);
                }
            }
        }
        if best_len < 64 && pos + 4 <= n {
            var cur = head4[pos_h4] as i64;
            var steps = max_chain;
            while cur >= 0 && steps > 0 {
                steps -= 1;
                let dist = pos - cur;
                if dist > wmask { break; }
                if (best_len < 4 || (pos + best_len < n && (src[cur + best_len - 1] == src[pos + best_len - 1] || src[cur + best_len] == src[pos + best_len])))
                    && binary::u32le(src, cur) == pos_u32 {
                    let l = lz_match_len_from(src, n, pos, cur, 4);
                    let d32 = (dist - 1) as u32;
                    let cost = p_m_hdr + pr.len_p[len_row + l - 2] + lz_dist_price(pr, l, d32);
                    let gain = (l as! i32) * 112 - cost;
                    if gain > best_gain {
                        best_gain = gain;
                        best_len = l;
                        best_back = 4 + (d32 as i64);
                        if l >= 64 { break; }
                    }
                }
                let nxt = prev[cur & wmask] as i64;
                if nxt >= cur { break; }
                cur = nxt;
            }
        }

        // Insert current position before lazy-1 peek.
        if pos + 3 <= n { head3a[lz_h3(src, pos)] = pos as! i32; }
        if pos + 4 <= n {
            prev[pos & wmask] = head4[pos_h4];
            head4[pos_h4] = pos as! i32;
        }
        ins_pos = pos + 1;

        // 3. Lazy-1 peek at pos + 1.
        if best_len >= 2 && best_len < 32 && pos + 5 <= n {
            let p1 = pos + 1;
            let ps1 = p1 & cfg.pos_mask;
            let len_row1 = ps1 * 272;
            var ngain: i32 = 0;
            for r in 0..4 {
                let d = (e.reps[r] as i64) + 1;
                if d <= p1 && src[p1 - d] == src[p1] {
                    let l = lz_match_len_from(src, n, p1, p1 - d, 1);
                    if l >= 2 {
                        let cost = p_r_base + 32 + pr.rep_len_p[len_row1 + l - 2];
                        let g = (l as! i32) * 112 - cost;
                        if g > ngain { ngain = g; }
                    }
                }
            }
            let c3p = head3a[lz_h3(src, p1)] as i64;
            if c3p >= 0 && p1 - c3p <= 16384 && src[c3p] == src[p1] && src[c3p + 1] == src[p1 + 1] && src[c3p + 2] == src[p1 + 2] {
                let l = lz_match_len_from(src, n, p1, c3p, 3);
                let cost = p_m_hdr + pr.len_p[len_row1 + l - 2] + lz_dist_price(pr, l, (p1 - c3p - 1) as u32);
                let g = (l as! i32) * 112 - cost;
                if g > ngain { ngain = g; }
            }
            let p1_u32 = binary::u32le(src, p1);
            let p1_h4 = ((p1_u32 * 0x9E3779B1) >> h4_shift) as i64;
            var cur = head4[p1_h4] as i64;
            var steps: i64 = 4;
            while cur >= 0 && steps > 0 {
                steps -= 1;
                let dist = p1 - cur;
                if dist > wmask { break; }
                if binary::u32le(src, cur) == p1_u32 {
                    let l = lz_match_len_from(src, n, p1, cur, 4);
                    let cost = p_m_hdr + pr.len_p[len_row1 + l - 2] + lz_dist_price(pr, l, (dist - 1) as u32);
                    let g = (l as! i32) * 112 - cost;
                    if g > ngain {
                        ngain = g;
                        if l >= 32 { break; }
                    }
                }
                let nxt = prev[cur & wmask] as i64;
                if nxt >= cur { break; }
                cur = nxt;
            }
            if ngain > best_gain + 64 {
                best_len = 1;
                best_back = if rep0_d <= pos && src[pos - rep0_d] == src[pos] { 0 } else { -1 };
            }
        }

        // 4. Emit token.
        lz_emit_token(e, cfg, out, src, pos, best_len, best_back);
        pos += best_len;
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
    let l_fail = x64_new_label(s);
    x64_bind(s, l_fail);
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
    x64_test_rr(s, true, RAX, RAX);
    x64_jcc(s, CC_NE, l_fail);
    if ro_len > 0 {
        x64_mov_ri32(s, RAX, 10);
        x64_mov_ri_opt(s, true, RDI, ro_vaddr);
        x64_mov_ri_opt(s, true, RSI, align_up(ro_len, 4096));
        x64_mov_ri32(s, RDX, 1);
        x64_syscall(s);
        x64_test_rr(s, true, RAX, RAX);
        x64_jcc(s, CC_NE, l_fail);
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
    var plain_len: u64 = 0;
    if static_is_tiny(EM_X86_64, code_len, ro_len, -1, state_bytes, false, false) {
        plain_len = align_up(ELF_TINY_CODE + code_len, 16) + ro_len;
    } else {
        let ro_off = static_ro_offset(code_len,ro_len,state_bytes == 0);
        plain_len = ELF_CODE_OFFSET + code_len;
        if ro_len != 0 && ro_off != ELF_PACKED_RO { plain_len = ro_off + ro_len; }
    }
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
