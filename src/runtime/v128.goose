namespace wrt;

import std;
import math;
import binary;
import types.types;
import runtime.numeric;

// ---- 128-bit lane accessors (little-endian) ----

fn v128_get_u8(lo: u64, hi: u64, lane: i64) -> u8 {
    if lane < 8 { return ((lo >> (lane * 8)) & 0xFF) as! u8; }
    return ((hi >> ((lane - 8) * 8)) & 0xFF) as! u8;
}

fn v128_set_u8(lo: u64&, hi: u64&, lane: i64, val: u8) {
    let v: u64 = val;
    if lane < 8 {
        let sh = lane * 8;
        lo = (lo & ~((0xFF as u64) << sh)) | (v << sh);
    } else {
        let sh = (lane - 8) * 8;
        hi = (hi & ~((0xFF as u64) << sh)) | (v << sh);
    }
}

fn v128_get_u16(lo: u64, hi: u64, lane: i64) -> u16 {
    if lane < 4 { return ((lo >> (lane * 16)) & 0xFFFF) as! u16; }
    return ((hi >> ((lane - 4) * 16)) & 0xFFFF) as! u16;
}

fn v128_set_u16(lo: u64&, hi: u64&, lane: i64, val: u16) {
    let v: u64 = val;
    if lane < 4 {
        let sh = lane * 16;
        lo = (lo & ~((0xFFFF as u64) << sh)) | (v << sh);
    } else {
        let sh = (lane - 4) * 16;
        hi = (hi & ~((0xFFFF as u64) << sh)) | (v << sh);
    }
}

fn v128_get_u32(lo: u64, hi: u64, lane: i64) -> u32 {
    if lane == 0 { return lo as! u32; }
    if lane == 1 { return (lo >> 32) as! u32; }
    if lane == 2 { return hi as! u32; }
    return (hi >> 32) as! u32;
}

fn v128_set_u32(lo: u64&, hi: u64&, lane: i64, val: u32) {
    let v: u64 = val;
    if lane == 0 { lo = (lo & 0xFFFFFFFF00000000) | v; }
    else if lane == 1 { lo = (lo & 0x00000000FFFFFFFF) | (v << 32); }
    else if lane == 2 { hi = (hi & 0xFFFFFFFF00000000) | v; }
    else { hi = (hi & 0x00000000FFFFFFFF) | (v << 32); }
}

fn v128_get_u64(lo: u64, hi: u64, lane: i64) -> u64 {
    if lane == 0 { return lo; }
    return hi;
}

fn v128_set_u64(lo: u64&, hi: u64&, lane: i64, val: u64) {
    if lane == 0 { lo = val; } else { hi = val; }
}

fn sat_i8(x: i64) -> u8 {
    if x < -128 { return (-128 as i8) as! u8; }
    if x > 127 { return 127; }
    return (x as! i8) as! u8;
}

fn sat_u8(x: i64) -> u8 {
    if x < 0 { return 0; }
    if x > 255 { return 255; }
    return x as! u8;
}

fn sat_i16(x: i64) -> u16 {
    if x < -32768 { return (-32768 as i16) as! u16; }
    if x > 32767 { return 32767; }
    return (x as! i16) as! u16;
}

fn sat_u16(x: i64) -> u16 {
    if x < 0 { return 0; }
    if x > 65535 { return 65535; }
    return x as! u16;
}

fn eval_simd_unary(op: u16, a_lo: u64, a_hi: u64) -> u64, u64 {
    var rlo: u64 = 0;
    var rhi: u64 = 0;
    let sub = op & 0xFF;
    if op >= 0xFA00 && op <= 0xFAFF {
        // Relaxed SIMD unary: trunc_f32x4_s/u, trunc_f64x2_s/u_zero
        if sub == 1 || sub == 5 {
            for i in 4 {
                let f = binary::f32_of_bits(v128_get_u32(a_lo, a_hi, i));
                let res: u32 = if sub == 1 { i32_trunc_sat_f64_s(f) as! u32 } else { i32_trunc_sat_f64_u(f) };
                v128_set_u32(rlo, rhi, i, res);
            }
            return rlo, rhi;
        }
        if sub == 6 || sub == 7 {
            for i in 2 {
                let f = binary::f64_of_bits(v128_get_u64(a_lo, a_hi, i));
                let res: u32 = if sub == 6 { i32_trunc_sat_f64_s(f) as! u32 } else { i32_trunc_sat_f64_u(f) };
                v128_set_u32(rlo, rhi, i, res);
            }
            return rlo, rhi;
        }
        return a_lo, a_hi;
    }
    if sub == 77 { return ~a_lo, ~a_hi; } // v128.not
    if sub == 94 {
        // f32x4.demote_f64x2_zero
        for i in 2 {
            let f = binary::f64_of_bits(v128_get_u64(a_lo, a_hi, i));
            let f32v = f as! f32;
            v128_set_u32(rlo, rhi, i, f32_canon_nan(f32v));
        }
        return rlo, rhi;
    }
    if sub == 95 {
        // f64x2.promote_low_f32x4
        for i in 2 {
            let f: f64 = binary::f32_of_bits(v128_get_u32(a_lo, a_hi, i));
            v128_set_u64(rlo, rhi, i, f64_canon_nan(f));
        }
        return rlo, rhi;
    }
    if sub == 96 {
        // i8x16.abs
        for i in 16 {
            let v: i64 = (v128_get_u8(a_lo, a_hi, i) as! i8);
            let av = if v < 0 { -v } else { v };
            v128_set_u8(rlo, rhi, i, (av as! i8) as! u8);
        }
        return rlo, rhi;
    }
    if sub == 97 {
        // i8x16.neg
        for i in 16 {
            let v: u32 = v128_get_u8(a_lo, a_hi, i);
            v128_set_u8(rlo, rhi, i, ((0 as u32) - v) as! u8);
        }
        return rlo, rhi;
    }
    if sub == 98 {
        // i8x16.popcnt
        for i in 16 {
            let v: u32 = v128_get_u8(a_lo, a_hi, i);
            v128_set_u8(rlo, rhi, i, popcnt32(v) as! u8);
        }
        return rlo, rhi;
    }
    if sub == 103 || sub == 104 || sub == 105 || sub == 106 {
        // f32x4.ceil / floor / trunc / nearest
        for i in 4 {
            let b = v128_get_u32(a_lo, a_hi, i);
            var rb = b;
            if f32_is_nan_bits(b) { rb = CANON_F32_NAN; }
            else {
                let x = binary::f32_of_bits(b);
                if sub == 103 { rb = f32_canon_nan(ceil(x)); }
                else if sub == 104 { rb = f32_canon_nan(floor(x)); }
                else if sub == 105 { rb = f32_canon_nan(trunc(x)); }
                else { rb = f32_nearest_bits(b); }
            }
            v128_set_u32(rlo, rhi, i, rb);
        }
        return rlo, rhi;
    }
    if sub == 116 || sub == 117 || sub == 122 || sub == 123 || sub == 148 || sub == 149 {
        // f64x2.ceil / floor / trunc / nearest -> 116=ceil, 117=floor, 122=trunc, 123=nearest
        for i in 2 {
            let b = v128_get_u64(a_lo, a_hi, i);
            var rb = b;
            if f64_is_nan_bits(b) { rb = CANON_F64_NAN; }
            else {
                let x = binary::f64_of_bits(b);
                if sub == 116 { rb = f64_canon_nan(ceil(x)); }
                else if sub == 117 { rb = f64_canon_nan(floor(x)); }
                else if sub == 122 { rb = f64_canon_nan(trunc(x)); }
                else { rb = f64_nearest_bits(b); }
            }
            v128_set_u64(rlo, rhi, i, rb);
        }
        return rlo, rhi;
    }
    if sub == 124 || sub == 125 {
        // i16x8.extadd_pairwise_i8x16_s / _u
        for i in 8 {
            let b0 = v128_get_u8(a_lo, a_hi, i * 2);
            let b1 = v128_get_u8(a_lo, a_hi, i * 2 + 1);
            let sum: i64 = if sub == 124 { (b0 as! i8) + (b1 as! i8) } else { b0 + b1 };
            v128_set_u16(rlo, rhi, i, (sum as! i16) as! u16);
        }
        return rlo, rhi;
    }
    if sub == 126 || sub == 127 {
        // i32x4.extadd_pairwise_i16x8_s / _u
        for i in 4 {
            let h0 = v128_get_u16(a_lo, a_hi, i * 2);
            let h1 = v128_get_u16(a_lo, a_hi, i * 2 + 1);
            let sum: i64 = if sub == 126 { (h0 as! i16) + (h1 as! i16) } else { h0 + h1 };
            v128_set_u32(rlo, rhi, i, (sum as! i32) as! u32);
        }
        return rlo, rhi;
    }
    if sub == 128 || sub == 129 {
        // i16x8.abs / neg
        for i in 8 {
            let u = v128_get_u16(a_lo, a_hi, i);
            let s: i64 = u as! i16;
            let res: u16 = if sub == 128 { (if s < 0 { -s } else { s }) as! u16 } else { ((0 as u32) - u) as! u16 };
            v128_set_u16(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    if sub >= 135 && sub <= 138 {
        // i16x8.extend_low/high_i8x16_s/u
        let is_high = sub == 136 || sub == 138;
        let is_signed = sub == 135 || sub == 136;
        let base = if is_high { 8 } else { 0 };
        for i in 8 {
            let b = v128_get_u8(a_lo, a_hi, base + i);
            let v: u16 = if is_signed { ((b as! i8) as i16) as! u16 } else { b };
            v128_set_u16(rlo, rhi, i, v);
        }
        return rlo, rhi;
    }
    if sub == 160 || sub == 161 {
        // i32x4.abs / neg
        for i in 4 {
            let u = v128_get_u32(a_lo, a_hi, i);
            let s: i64 = u as! i32;
            let res: u32 = if sub == 160 { (if s < 0 { -s } else { s }) as! u32 } else { (0 as u32) - u };
            v128_set_u32(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    if sub >= 167 && sub <= 170 {
        // i32x4.extend_low/high_i16x8_s/u
        let is_high = sub == 168 || sub == 170;
        let is_signed = sub == 167 || sub == 168;
        let base = if is_high { 4 } else { 0 };
        for i in 4 {
            let h = v128_get_u16(a_lo, a_hi, base + i);
            let v: u32 = if is_signed { ((h as! i16) as i32) as! u32 } else { h };
            v128_set_u32(rlo, rhi, i, v);
        }
        return rlo, rhi;
    }
    if sub == 192 || sub == 193 {
        // i64x2.abs / neg
        for i in 2 {
            let u = v128_get_u64(a_lo, a_hi, i);
            let s = u as! i64;
            let res: u64 = if sub == 192 { if s < 0 { (0 as u64) - u } else { u } } else { (0 as u64) - u };
            v128_set_u64(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    if sub >= 199 && sub <= 202 {
        // i64x2.extend_low/high_i32x4_s/u
        let is_high = sub == 200 || sub == 202;
        let is_signed = sub == 199 || sub == 200;
        let base = if is_high { 2 } else { 0 };
        for i in 2 {
            let w = v128_get_u32(a_lo, a_hi, base + i);
            let v: u64 = if is_signed { ((w as! i32) as i64) as! u64 } else { w };
            v128_set_u64(rlo, rhi, i, v);
        }
        return rlo, rhi;
    }
    if sub == 224 || sub == 225 || sub == 227 {
        // f32x4.abs / neg / sqrt
        for i in 4 {
            let b = v128_get_u32(a_lo, a_hi, i);
            var rb = b;
            if sub == 224 { rb = b & 0x7FFFFFFF; }
            else if sub == 225 { rb = b ^ 0x80000000; }
            else { rb = f32_canon_nan(sqrt(binary::f32_of_bits(b))); }
            v128_set_u32(rlo, rhi, i, rb);
        }
        return rlo, rhi;
    }
    if sub == 236 || sub == 237 || sub == 239 {
        // f64x2.abs / neg / sqrt
        for i in 2 {
            let b = v128_get_u64(a_lo, a_hi, i);
            var rb = b;
            if sub == 236 { rb = b & 0x7FFFFFFFFFFFFFFF; }
            else if sub == 237 { rb = b ^ 0x8000000000000000; }
            else { rb = f64_canon_nan(sqrt(binary::f64_of_bits(b))); }
            v128_set_u64(rlo, rhi, i, rb);
        }
        return rlo, rhi;
    }
    if sub == 248 || sub == 249 {
        // i32x4.trunc_sat_f32x4_s / _u
        for i in 4 {
            let f: f64 = binary::f32_of_bits(v128_get_u32(a_lo, a_hi, i));
            let res: u32 = if sub == 248 { i32_trunc_sat_f64_s(f) as! u32 } else { i32_trunc_sat_f64_u(f) };
            v128_set_u32(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    if sub == 250 || sub == 251 {
        // f32x4.convert_i32x4_s / _u
        for i in 4 {
            let w = v128_get_u32(a_lo, a_hi, i);
            let f: f32 = if sub == 250 { (w as! i32) as! f32 } else { w as! f32 };
            v128_set_u32(rlo, rhi, i, binary::bits_of_f32(f));
        }
        return rlo, rhi;
    }
    if sub == 252 || sub == 253 {
        // i32x4.trunc_sat_f64x2_s_zero / _u_zero
        for i in 2 {
            let f = binary::f64_of_bits(v128_get_u64(a_lo, a_hi, i));
            let res: u32 = if sub == 252 { i32_trunc_sat_f64_s(f) as! u32 } else { i32_trunc_sat_f64_u(f) };
            v128_set_u32(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    if sub == 254 || sub == 255 {
        // f64x2.convert_low_i32x4_s / _u
        for i in 2 {
            let w = v128_get_u32(a_lo, a_hi, i);
            let f: f64 = if sub == 254 { (w as! i32) } else { w };
            v128_set_u64(rlo, rhi, i, binary::bits_of_f64(f));
        }
        return rlo, rhi;
    }
    return a_lo, a_hi;
}

fn eval_simd_binary(op: u16, a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64) -> u64, u64 {
    var rlo: u64 = 0;
    var rhi: u64 = 0;
    let sub = op & 0xFF;

    // Relaxed SIMD binary (0xFA..)
    if op >= 0xFA00 && op <= 0xFAFF {
        if sub == 0 {
            // i8x16.relaxed_swizzle
            for i in 16 {
                let idx = v128_get_u8(b_lo, b_hi, i);
                let val: u8 = if idx < 16 { v128_get_u8(a_lo, a_hi, idx) } else { 0 };
                v128_set_u8(rlo, rhi, i, val);
            }
            return rlo, rhi;
        }
        if sub == 14 || sub == 15 {
            // f32x4.relaxed_min / relaxed_max
            for i in 4 {
                let ab = v128_get_u32(a_lo, a_hi, i);
                let bb = v128_get_u32(b_lo, b_hi, i);
                let fa = binary::f32_of_bits(ab);
                let fb = binary::f32_of_bits(bb);
                let res = if sub == 14 { if fa < fb { ab } else { bb } } else { if fa > fb { ab } else { bb } };
                v128_set_u32(rlo, rhi, i, res);
            }
            return rlo, rhi;
        }
        if sub == 16 || sub == 17 {
            // f64x2.relaxed_min / relaxed_max
            for i in 2 {
                let ab = v128_get_u64(a_lo, a_hi, i);
                let bb = v128_get_u64(b_lo, b_hi, i);
                let fa = binary::f64_of_bits(ab);
                let fb = binary::f64_of_bits(bb);
                let res = if sub == 16 { if fa < fb { ab } else { bb } } else { if fa > fb { ab } else { bb } };
                v128_set_u64(rlo, rhi, i, res);
            }
            return rlo, rhi;
        }
        if sub == 18 {
            // i16x8.relaxed_q15mulr_s
            for i in 8 {
                let x: i64 = v128_get_u16(a_lo, a_hi, i) as! i16;
                let y: i64 = v128_get_u16(b_lo, b_hi, i) as! i16;
                v128_set_u16(rlo, rhi, i, sat_i16((x * y + 0x4000) >> 15));
            }
            return rlo, rhi;
        }
        if sub == 2 || sub == 3 || sub == 4 {
            // i16x8.relaxed_dot_i8x16_i7x16_s (sub 18 vs sub 2)
            for i in 8 {
                let a0: i64 = v128_get_u8(a_lo, a_hi, i * 2) as! i8;
                let a1: i64 = v128_get_u8(a_lo, a_hi, i * 2 + 1) as! i8;
                let b0: i64 = v128_get_u8(b_lo, b_hi, i * 2) as! i8;
                let b1: i64 = v128_get_u8(b_lo, b_hi, i * 2 + 1) as! i8;
                v128_set_u16(rlo, rhi, i, ((a0 * b0 + a1 * b1) as! i16) as! u16);
            }
            return rlo, rhi;
        }
        return rlo, rhi;
    }

    // i8x16.swizzle (14)
    if sub == 14 {
        for i in 16 {
            let idx = v128_get_u8(b_lo, b_hi, i);
            let val: u8 = if idx < 16 { v128_get_u8(a_lo, a_hi, idx) } else { 0 };
            v128_set_u8(rlo, rhi, i, val);
        }
        return rlo, rhi;
    }
    // Bitwise: 78=and, 79=andnot, 80=or, 81=xor
    if sub == 78 { return a_lo & b_lo, a_hi & b_hi; }
    if sub == 79 { return a_lo & ~b_lo, a_hi & ~b_hi; }
    if sub == 80 { return a_lo | b_lo, a_hi | b_hi; }
    if sub == 81 { return a_lo ^ b_lo, a_hi ^ b_hi; }

    // i8x16 comparisons: 35..44
    if sub >= 35 && sub <= 44 {
        for i in 16 {
            let ua = v128_get_u8(a_lo, a_hi, i);
            let ub = v128_get_u8(b_lo, b_hi, i);
            let sa = ua as! i8;
            let sb = ub as! i8;
            var ok = false;
            if sub == 35 { ok = ua == ub; }
            else if sub == 36 { ok = ua != ub; }
            else if sub == 37 { ok = sa < sb; }
            else if sub == 38 { ok = ua < ub; }
            else if sub == 39 { ok = sa > sb; }
            else if sub == 40 { ok = ua > ub; }
            else if sub == 41 { ok = sa <= sb; }
            else if sub == 42 { ok = ua <= ub; }
            else if sub == 43 { ok = sa >= sb; }
            else { ok = ua >= ub; }
            v128_set_u8(rlo, rhi, i, if ok { 0xFF } else { 0 });
        }
        return rlo, rhi;
    }
    // i16x8 comparisons: 45..54
    if sub >= 45 && sub <= 54 {
        for i in 8 {
            let ua = v128_get_u16(a_lo, a_hi, i);
            let ub = v128_get_u16(b_lo, b_hi, i);
            let sa = ua as! i16;
            let sb = ub as! i16;
            var ok = false;
            if sub == 45 { ok = ua == ub; }
            else if sub == 46 { ok = ua != ub; }
            else if sub == 47 { ok = sa < sb; }
            else if sub == 48 { ok = ua < ub; }
            else if sub == 49 { ok = sa > sb; }
            else if sub == 50 { ok = ua > ub; }
            else if sub == 51 { ok = sa <= sb; }
            else if sub == 52 { ok = ua <= ub; }
            else if sub == 53 { ok = sa >= sb; }
            else { ok = ua >= ub; }
            v128_set_u16(rlo, rhi, i, if ok { 0xFFFF } else { 0 });
        }
        return rlo, rhi;
    }
    // i32x4 comparisons: 55..64
    if sub >= 55 && sub <= 64 {
        for i in 4 {
            let ua = v128_get_u32(a_lo, a_hi, i);
            let ub = v128_get_u32(b_lo, b_hi, i);
            let sa = ua as! i32;
            let sb = ub as! i32;
            var ok = false;
            if sub == 55 { ok = ua == ub; }
            else if sub == 56 { ok = ua != ub; }
            else if sub == 57 { ok = sa < sb; }
            else if sub == 58 { ok = ua < ub; }
            else if sub == 59 { ok = sa > sb; }
            else if sub == 60 { ok = ua > ub; }
            else if sub == 61 { ok = sa <= sb; }
            else if sub == 62 { ok = ua <= ub; }
            else if sub == 63 { ok = sa >= sb; }
            else { ok = ua >= ub; }
            v128_set_u32(rlo, rhi, i, if ok { 0xFFFFFFFF } else { 0 });
        }
        return rlo, rhi;
    }
    // f32x4 comparisons: 65..70
    if sub >= 65 && sub <= 70 {
        for i in 4 {
            let fa = binary::f32_of_bits(v128_get_u32(a_lo, a_hi, i));
            let fb = binary::f32_of_bits(v128_get_u32(b_lo, b_hi, i));
            var ok = false;
            if sub == 65 { ok = fa == fb; }
            else if sub == 66 { ok = fa != fb; }
            else if sub == 67 { ok = fa < fb; }
            else if sub == 68 { ok = fa > fb; }
            else if sub == 69 { ok = fa <= fb; }
            else { ok = fa >= fb; }
            v128_set_u32(rlo, rhi, i, if ok { 0xFFFFFFFF } else { 0 });
        }
        return rlo, rhi;
    }
    // f64x2 comparisons: 71..76
    if sub >= 71 && sub <= 76 {
        for i in 2 {
            let fa = binary::f64_of_bits(v128_get_u64(a_lo, a_hi, i));
            let fb = binary::f64_of_bits(v128_get_u64(b_lo, b_hi, i));
            var ok = false;
            if sub == 71 { ok = fa == fb; }
            else if sub == 72 { ok = fa != fb; }
            else if sub == 73 { ok = fa < fb; }
            else if sub == 74 { ok = fa > fb; }
            else if sub == 75 { ok = fa <= fb; }
            else { ok = fa >= fb; }
            v128_set_u64(rlo, rhi, i, if ok { 0xFFFFFFFFFFFFFFFF } else { 0 });
        }
        return rlo, rhi;
    }
    // i64x2 comparisons: 214..219
    if sub >= 214 && sub <= 219 {
        for i in 2 {
            let sa = v128_get_u64(a_lo, a_hi, i) as! i64;
            let sb = v128_get_u64(b_lo, b_hi, i) as! i64;
            var ok = false;
            if sub == 214 { ok = sa == sb; }
            else if sub == 215 { ok = sa != sb; }
            else if sub == 216 { ok = sa < sb; }
            else if sub == 217 { ok = sa > sb; }
            else if sub == 218 { ok = sa <= sb; }
            else { ok = sa >= sb; }
            v128_set_u64(rlo, rhi, i, if ok { 0xFFFFFFFFFFFFFFFF } else { 0 });
        }
        return rlo, rhi;
    }
    // i8x16 narrow: 101=s, 102=u
    if sub == 101 || sub == 102 {
        for i in 8 {
            let va: i64 = v128_get_u16(a_lo, a_hi, i) as! i16;
            let vb: i64 = v128_get_u16(b_lo, b_hi, i) as! i16;
            if sub == 101 {
                v128_set_u8(rlo, rhi, i, sat_i8(va));
                v128_set_u8(rlo, rhi, 8 + i, sat_i8(vb));
            } else {
                v128_set_u8(rlo, rhi, i, sat_u8(va));
                v128_set_u8(rlo, rhi, 8 + i, sat_u8(vb));
            }
        }
        return rlo, rhi;
    }
    // i8x16 arithmetic: 110..123 (add, add_sat_s/u, sub, sub_sat_s/u, min_s/u, max_s/u, avgr_u)
    if (sub >= 110 && sub <= 115) || (sub >= 118 && sub <= 123) {
        for i in 16 {
            let ua = v128_get_u8(a_lo, a_hi, i);
            let ub = v128_get_u8(b_lo, b_hi, i);
            let sa: i64 = ua as! i8;
            let sb: i64 = ub as! i8;
            var res: u8 = 0;
            if sub == 110 { res = ((ua as u32) + (ub as u32)) as! u8; }
            else if sub == 111 { res = sat_i8(sa + sb); }
            else if sub == 112 { res = sat_u8((ua as i64) + (ub as i64)); }
            else if sub == 113 { res = ((ua as u32) - (ub as u32)) as! u8; }
            else if sub == 114 { res = sat_i8(sa - sb); }
            else if sub == 115 { res = sat_u8((ua as i64) - (ub as i64)); }
            else if sub == 118 { res = if sa < sb { ua } else { ub }; }
            else if sub == 119 { res = if ua < ub { ua } else { ub }; }
            else if sub == 120 { res = if sa > sb { ua } else { ub }; }
            else if sub == 121 { res = if ua > ub { ua } else { ub }; }
            else { res = (((ua as u32) + (ub as u32) + 1) >> 1) as! u8; }
            v128_set_u8(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    // i16x8 q15mulr_sat_s (130), narrow_i32x4_s/u (133, 134)
    if sub == 130 {
        for i in 8 {
            let sa: i64 = v128_get_u16(a_lo, a_hi, i) as! i16;
            let sb: i64 = v128_get_u16(b_lo, b_hi, i) as! i16;
            v128_set_u16(rlo, rhi, i, sat_i16((sa * sb + 0x4000) >> 15));
        }
        return rlo, rhi;
    }
    if sub == 133 || sub == 134 {
        for i in 4 {
            let va: i64 = v128_get_u32(a_lo, a_hi, i) as! i32;
            let vb: i64 = v128_get_u32(b_lo, b_hi, i) as! i32;
            if sub == 133 {
                v128_set_u16(rlo, rhi, i, sat_i16(va));
                v128_set_u16(rlo, rhi, 4 + i, sat_i16(vb));
            } else {
                v128_set_u16(rlo, rhi, i, sat_u16(va));
                v128_set_u16(rlo, rhi, 4 + i, sat_u16(vb));
            }
        }
        return rlo, rhi;
    }
    // i16x8 arithmetic: 142..155
    if (sub >= 142 && sub <= 147) || (sub >= 149 && sub <= 155) {
        for i in 8 {
            let ua = v128_get_u16(a_lo, a_hi, i);
            let ub = v128_get_u16(b_lo, b_hi, i);
            let sa: i64 = ua as! i16;
            let sb: i64 = ub as! i16;
            var res: u16 = 0;
            if sub == 142 { res = ((ua as u32) + (ub as u32)) as! u16; }
            else if sub == 143 { res = sat_i16(sa + sb); }
            else if sub == 144 { res = sat_u16((ua as i64) + (ub as i64)); }
            else if sub == 145 { res = ((ua as u32) - (ub as u32)) as! u16; }
            else if sub == 146 { res = sat_i16(sa - sb); }
            else if sub == 147 { res = sat_u16((ua as i64) - (ub as i64)); }
            else if sub == 149 { res = ((ua as u32) * (ub as u32)) as! u16; }
            else if sub == 150 { res = if sa < sb { ua } else { ub }; }
            else if sub == 151 { res = if ua < ub { ua } else { ub }; }
            else if sub == 152 { res = if sa > sb { ua } else { ub }; }
            else if sub == 153 { res = if ua > ub { ua } else { ub }; }
            else { res = (((ua as u32) + (ub as u32) + 1) >> 1) as! u16; }
            v128_set_u16(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    // i16x8.extmul (156..159)
    if sub >= 156 && sub <= 159 {
        let is_high = sub == 157 || sub == 159;
        let is_signed = sub == 156 || sub == 157;
        let base = if is_high { 8 } else { 0 };
        for i in 8 {
            let ba = v128_get_u8(a_lo, a_hi, base + i);
            let bb = v128_get_u8(b_lo, b_hi, base + i);
            let prod: i64 = if is_signed { ((ba as! i8) as i64) * ((bb as! i8) as i64) } else { (ba as i64) * (bb as i64) };
            v128_set_u16(rlo, rhi, i, (prod as! i16) as! u16);
        }
        return rlo, rhi;
    }
    // i32x4 arithmetic: 174, 177, 181..186
    if sub == 174 || sub == 177 || (sub >= 181 && sub <= 186) {
        if sub == 186 {
            // i32x4.dot_i16x8_s
            for i in 4 {
                let a0: i64 = v128_get_u16(a_lo, a_hi, i * 2) as! i16;
                let a1: i64 = v128_get_u16(a_lo, a_hi, i * 2 + 1) as! i16;
                let b0: i64 = v128_get_u16(b_lo, b_hi, i * 2) as! i16;
                let b1: i64 = v128_get_u16(b_lo, b_hi, i * 2 + 1) as! i16;
                v128_set_u32(rlo, rhi, i, ((a0 * b0 + a1 * b1) as! i32) as! u32);
            }
            return rlo, rhi;
        }
        for i in 4 {
            let ua = v128_get_u32(a_lo, a_hi, i);
            let ub = v128_get_u32(b_lo, b_hi, i);
            let sa = ua as! i32;
            let sb = ub as! i32;
            var res: u32 = 0;
            if sub == 174 { res = ua + ub; }
            else if sub == 177 { res = ua - ub; }
            else if sub == 181 { res = ua * ub; }
            else if sub == 182 { res = if sa < sb { ua } else { ub }; }
            else if sub == 183 { res = if ua < ub { ua } else { ub }; }
            else if sub == 184 { res = if sa > sb { ua } else { ub }; }
            else { res = if ua > ub { ua } else { ub }; }
            v128_set_u32(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    // i32x4.extmul (188..191)
    if sub >= 188 && sub <= 191 {
        let is_high = sub == 189 || sub == 191;
        let is_signed = sub == 188 || sub == 189;
        let base = if is_high { 4 } else { 0 };
        for i in 4 {
            let ha = v128_get_u16(a_lo, a_hi, base + i);
            let hb = v128_get_u16(b_lo, b_hi, base + i);
            let prod: i64 = if is_signed { ((ha as! i16) as i64) * ((hb as! i16) as i64) } else { (ha as i64) * (hb as i64) };
            v128_set_u32(rlo, rhi, i, (prod as! i32) as! u32);
        }
        return rlo, rhi;
    }
    // i64x2 arithmetic: 206=add, 209=sub, 213=mul
    if sub == 206 || sub == 209 || sub == 213 {
        for i in 2 {
            let ua = v128_get_u64(a_lo, a_hi, i);
            let ub = v128_get_u64(b_lo, b_hi, i);
            let res: u64 = if sub == 206 { ua + ub } else if sub == 209 { ua - ub } else { ua * ub };
            v128_set_u64(rlo, rhi, i, res);
        }
        return rlo, rhi;
    }
    // i64x2.extmul (220..223)
    if sub >= 220 && sub <= 223 {
        let is_high = sub == 221 || sub == 223;
        let is_signed = sub == 220 || sub == 221;
        let base = if is_high { 2 } else { 0 };
        for i in 2 {
            let wa = v128_get_u32(a_lo, a_hi, base + i);
            let wb = v128_get_u32(b_lo, b_hi, base + i);
            let prod: u64 = if is_signed { (((wa as! i32) as i64) * ((wb as! i32) as i64)) as! u64 } else { (wa as u64) * (wb as u64) };
            v128_set_u64(rlo, rhi, i, prod);
        }
        return rlo, rhi;
    }
    // f32x4 binary: 228..235 (add, sub, mul, div, min, max, pmin, pmax)
    if sub >= 228 && sub <= 235 {
        for i in 4 {
            let ab = v128_get_u32(a_lo, a_hi, i);
            let bb = v128_get_u32(b_lo, b_hi, i);
            let fa = binary::f32_of_bits(ab);
            let fb = binary::f32_of_bits(bb);
            var rb: u32 = 0;
            if sub == 228 { rb = f32_canon_nan(fa + fb); }
            else if sub == 229 { rb = f32_canon_nan(fa - fb); }
            else if sub == 230 { rb = f32_canon_nan(fa * fb); }
            else if sub == 231 { rb = f32_canon_nan(fa / fb); }
            else if sub == 232 { rb = f32_min_bits(ab, bb); }
            else if sub == 233 { rb = f32_max_bits(ab, bb); }
            else if sub == 234 { rb = if fb < fa { bb } else { ab }; }
            else { rb = if fa < fb { bb } else { ab }; }
            v128_set_u32(rlo, rhi, i, rb);
        }
        return rlo, rhi;
    }
    // f64x2 binary: 240..247
    if sub >= 240 && sub <= 247 {
        for i in 2 {
            let ab = v128_get_u64(a_lo, a_hi, i);
            let bb = v128_get_u64(b_lo, b_hi, i);
            let fa = binary::f64_of_bits(ab);
            let fb = binary::f64_of_bits(bb);
            var rb: u64 = 0;
            if sub == 240 { rb = f64_canon_nan(fa + fb); }
            else if sub == 241 { rb = f64_canon_nan(fa - fb); }
            else if sub == 242 { rb = f64_canon_nan(fa * fb); }
            else if sub == 243 { rb = f64_canon_nan(fa / fb); }
            else if sub == 244 { rb = f64_min_bits(ab, bb); }
            else if sub == 245 { rb = f64_max_bits(ab, bb); }
            else if sub == 246 { rb = if fb < fa { bb } else { ab }; }
            else { rb = if fa < fb { bb } else { ab }; }
            v128_set_u64(rlo, rhi, i, rb);
        }
        return rlo, rhi;
    }
    return rlo, rhi;
}

fn eval_simd_shift(op: u16, a_lo: u64, a_hi: u64, shift_val: u32) -> u64, u64 {
    var rlo: u64 = 0;
    var rhi: u64 = 0;
    let sub = op & 0xFF;
    if sub >= 107 && sub <= 109 {
        let s = shift_val & 7;
        for i in 16 {
            let u = v128_get_u8(a_lo, a_hi, i);
            let res: u8 = if sub == 107 { (u << s) as! u8 }
                else if sub == 108 { ((u as! i8) >> s) as! u8 }
                else { u >> s };
            v128_set_u8(rlo, rhi, i, res);
        }
    } else if sub >= 139 && sub <= 141 {
        let s = shift_val & 15;
        for i in 8 {
            let u = v128_get_u16(a_lo, a_hi, i);
            let res: u16 = if sub == 139 { (u << s) as! u16 }
                else if sub == 140 { ((u as! i16) >> s) as! u16 }
                else { u >> s };
            v128_set_u16(rlo, rhi, i, res);
        }
    } else if sub >= 171 && sub <= 173 {
        let s = shift_val & 31;
        for i in 4 {
            let u = v128_get_u32(a_lo, a_hi, i);
            let res: u32 = if sub == 171 { u << s }
                else if sub == 172 { ((u as! i32) >> s) as! u32 }
                else { u >> s };
            v128_set_u32(rlo, rhi, i, res);
        }
    } else {
        let s = shift_val & 63;
        for i in 2 {
            let u = v128_get_u64(a_lo, a_hi, i);
            let res: u64 = if sub == 203 { u << s }
                else if sub == 204 { ((u as! i64) >> s) as! u64 }
                else { u >> s };
            v128_set_u64(rlo, rhi, i, res);
        }
    }
    return rlo, rhi;
}

fn eval_simd_ternary(op: u16, a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64, c_lo: u64, c_hi: u64) -> u64, u64 {
    if op == 0xFD52 {
        // v128.bitselect(v1, v2, c) = (v1 & c) | (v2 & ~c)
        return (a_lo & c_lo) | (b_lo & ~c_lo), (a_hi & c_hi) | (b_hi & ~c_hi);
    }
    var rlo: u64 = 0;
    var rhi: u64 = 0;
    let sub = op & 0xFF;
    // Relaxed SIMD ternary: 9=f32x4.relaxed_madd, 10=f32x4.relaxed_nmadd, 11=f64x2.relaxed_madd, 12=f64x2.relaxed_nmadd,
    // 13=i8x16/i16x8/i32x4/i64x2.relaxed_laneselect (Wait: 0xFA09..0xFA0C = laneselect, 0xFA05..0xFA08 = madd/nmadd, 0xFA13 = dot_add)
    if sub == 5 || sub == 6 {
        // f32x4.relaxed_madd / nmadd
        for i in 4 {
            let fa = binary::f32_of_bits(v128_get_u32(a_lo, a_hi, i));
            let fb = binary::f32_of_bits(v128_get_u32(b_lo, b_hi, i));
            let fc = binary::f32_of_bits(v128_get_u32(c_lo, c_hi, i));
            let r = if sub == 5 { fa * fb + fc } else { -(fa * fb) + fc };
            v128_set_u32(rlo, rhi, i, f32_canon_nan(r));
        }
        return rlo, rhi;
    }
    if sub == 7 || sub == 8 {
        // f64x2.relaxed_madd / nmadd
        for i in 2 {
            let fa = binary::f64_of_bits(v128_get_u64(a_lo, a_hi, i));
            let fb = binary::f64_of_bits(v128_get_u64(b_lo, b_hi, i));
            let fc = binary::f64_of_bits(v128_get_u64(c_lo, c_hi, i));
            let r = if sub == 7 { fa * fb + fc } else { -(fa * fb) + fc };
            v128_set_u64(rlo, rhi, i, f64_canon_nan(r));
        }
        return rlo, rhi;
    }
    if sub >= 9 && sub <= 12 {
        // relaxed_laneselect (bitselect semantics for high bit)
        return (a_lo & c_lo) | (b_lo & ~c_lo), (a_hi & c_hi) | (b_hi & ~c_hi);
    }
    if sub == 19 {
        // i32x4.relaxed_dot_i8x16_i7x16_add_s
        for i in 4 {
            var acc: i64 = v128_get_u32(c_lo, c_hi, i) as! i32;
            for k in 4 {
                let xa: i64 = v128_get_u8(a_lo, a_hi, i * 4 + k) as! i8;
                let xb: i64 = v128_get_u8(b_lo, b_hi, i * 4 + k) as! i8;
                acc += xa * xb;
            }
            v128_set_u32(rlo, rhi, i, (acc as! i32) as! u32);
        }
        return rlo, rhi;
    }
    return (a_lo & c_lo) | (b_lo & ~c_lo), (a_hi & c_hi) | (b_hi & ~c_hi);
}

fn eval_simd_to_i32(op: u16, a_lo: u64, a_hi: u64) -> u32 {
    let sub = op & 0xFF;
    if sub == 83 { return if (a_lo | a_hi) != 0 { 1 } else { 0 }; } // v128.any_true
    if sub == 99 {
        // i8x16.all_true
        for i in 16 { if v128_get_u8(a_lo, a_hi, i) == 0 { return 0; } }
        return 1;
    }
    if sub == 100 {
        // i8x16.bitmask
        var mask: u32 = 0;
        for i in 16 { if (v128_get_u8(a_lo, a_hi, i) & 0x80) != 0 { mask |= (1 as u32) << (i as u32); } }
        return mask;
    }
    if sub == 131 {
        for i in 8 { if v128_get_u16(a_lo, a_hi, i) == 0 { return 0; } }
        return 1;
    }
    if sub == 132 {
        var mask: u32 = 0;
        for i in 8 { if (v128_get_u16(a_lo, a_hi, i) & 0x8000) != 0 { mask |= (1 as u32) << (i as u32); } }
        return mask;
    }
    if sub == 163 {
        for i in 4 { if v128_get_u32(a_lo, a_hi, i) == 0 { return 0; } }
        return 1;
    }
    if sub == 164 {
        var mask: u32 = 0;
        for i in 4 { if (v128_get_u32(a_lo, a_hi, i) & 0x80000000) != 0 { mask |= (1 as u32) << (i as u32); } }
        return mask;
    }
    if sub == 195 {
        return if a_lo != 0 && a_hi != 0 { 1 } else { 0 };
    }
    // 196: i64x2.bitmask
    var mask: u32 = 0;
    if (a_lo & 0x8000000000000000) != 0 { mask |= 1; }
    if (a_hi & 0x8000000000000000) != 0 { mask |= 2; }
    return mask;
}
