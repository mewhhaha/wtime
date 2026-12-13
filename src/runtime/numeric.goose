namespace wrt;

import std;
import math;
import binary;
import types.error;

fn compare_i32(op: u16, a: u32, b: u32) -> bool {
    let sa = a as! i32;
    let sb = b as! i32;
    var r = false;
    if op == 0x46 { r = a == b; }
    else if op == 0x47 { r = a != b; }
    else if op == 0x48 { r = sa < sb; }
    else if op == 0x49 { r = a < b; }
    else if op == 0x4A { r = sa > sb; }
    else if op == 0x4B { r = a > b; }
    else if op == 0x4C { r = sa <= sb; }
    else if op == 0x4D { r = a <= b; }
    else if op == 0x4E { r = sa >= sb; }
    else { r = a >= b; }
    return r;
}

// ---- Integer bit ops ----

fn clz32(x: u32) -> u32 {
    if x == 0 { return 32; }
    var n: u32 = 0;
    var v = x;
    if (v & 0xFFFF0000) == 0 { n += 16; v <<= 16; }
    if (v & 0xFF000000) == 0 { n += 8; v <<= 8; }
    if (v & 0xF0000000) == 0 { n += 4; v <<= 4; }
    if (v & 0xC0000000) == 0 { n += 2; v <<= 2; }
    if (v & 0x80000000) == 0 { n += 1; }
    return n;
}

fn ctz32(x: u32) -> u32 {
    if x == 0 { return 32; }
    var n: u32 = 0;
    var v = x;
    if (v & 0x0000FFFF) == 0 { n += 16; v >>= 16; }
    if (v & 0x000000FF) == 0 { n += 8; v >>= 8; }
    if (v & 0x0000000F) == 0 { n += 4; v >>= 4; }
    if (v & 0x00000003) == 0 { n += 2; v >>= 2; }
    if (v & 0x00000001) == 0 { n += 1; }
    return n;
}

fn popcnt32(x: u32) -> u32 {
    var v = x;
    v = v - ((v >> 1) & 0x55555555);
    v = (v & 0x33333333) + ((v >> 2) & 0x33333333);
    return (((v + (v >> 4)) & 0x0F0F0F0F) * 0x01010101) >> 24;
}

fn clz64(x: u64) -> u64 {
    if x == 0 { return 64; }
    let hi = (x >> 32) as! u32;
    if hi != 0 { return clz32(hi); }
    return 32 + clz32(x as! u32);
}

fn ctz64(x: u64) -> u64 {
    if x == 0 { return 64; }
    let lo = x as! u32;
    if lo != 0 { return ctz32(lo); }
    return 32 + ctz32((x >> 32) as! u32);
}

fn popcnt64(x: u64) -> u64 {
    return (popcnt32(x as! u32) as u64) + (popcnt32((x >> 32) as! u32) as u64);
}

fn rotl32(x: u32, r: u32) -> u32 {
    let k = r & 31;
    if k == 0 { return x; }
    return (x << k) | (x >> (32 - k));
}

fn rotr32(x: u32, r: u32) -> u32 {
    let k = r & 31;
    if k == 0 { return x; }
    return (x >> k) | (x << (32 - k));
}

fn rotl64(x: u64, r: u64) -> u64 {
    let k = (r & 63) as u32;
    if k == 0 { return x; }
    return (x << k) | (x >> (64 - k));
}

fn rotr64(x: u64, r: u64) -> u64 {
    let k = (r & 63) as u32;
    if k == 0 { return x; }
    return (x >> k) | (x << (64 - k));
}

// ---- Integer division / remainder ----

fn i32_div_s(a: i32, b: i32) -> i32, wtype::Error {
    if b == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
    if a == -2147483648 && b == -1 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let a64: i64 = a;
    let b64: i64 = b;
    let q = (a64 / b64) as! i32;
    // Goose `/` is truncating for integers? Ensure C truncating division using magnitude!
    let neg = (a64 < 0) != (b64 < 0);
    let ua: u64 = if a64 < 0 { (0 as u64) - (a64 as! u64) } else { a64 as! u64 };
    let ub: u64 = if b64 < 0 { (0 as u64) - (b64 as! u64) } else { b64 as! u64 };
    let uq = ua / ub;
    let res: i64 = if neg { (0 - (uq as! i64)) } else { uq as! i64 };
    let _ = q;
    return res as! i32, wtype::err_ok();
}

fn i32_rem_s(a: i32, b: i32) -> i32, wtype::Error {
    if b == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
    if a == -2147483648 && b == -1 { return 0, wtype::err_ok(); }
    let a64: i64 = a;
    let b64: i64 = b;
    let ua: u64 = if a64 < 0 { (0 as u64) - (a64 as! u64) } else { a64 as! u64 };
    let ub: u64 = if b64 < 0 { (0 as u64) - (b64 as! u64) } else { b64 as! u64 };
    let ur = ua % ub;
    let res: i64 = if a64 < 0 { 0 - (ur as! i64) } else { ur as! i64 };
    return res as! i32, wtype::err_ok();
}

fn i64_div_s(a: i64, b: i64) -> i64, wtype::Error {
    if b == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
    let min_i64: i64 = (0x8000000000000000 as u64) as! i64;
    if a == min_i64 && b == -1 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let neg = (a < 0) != (b < 0);
    let ua: u64 = if a < 0 { (0 as u64) - (a as! u64) } else { a as! u64 };
    let ub: u64 = if b < 0 { (0 as u64) - (b as! u64) } else { b as! u64 };
    let uq = ua / ub;
    if neg { return ((0 as u64) - uq) as! i64, wtype::err_ok(); }
    return uq as! i64, wtype::err_ok();
}

fn i64_rem_s(a: i64, b: i64) -> i64, wtype::Error {
    if b == 0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerDivisionByZero, "integer divide by zero"); }
    let min_i64: i64 = (0x8000000000000000 as u64) as! i64;
    if a == min_i64 && b == -1 { return 0, wtype::err_ok(); }
    let ua: u64 = if a < 0 { (0 as u64) - (a as! u64) } else { a as! u64 };
    let ub: u64 = if b < 0 { (0 as u64) - (b as! u64) } else { b as! u64 };
    let ur = ua % ub;
    if a < 0 { return ((0 as u64) - ur) as! i64, wtype::err_ok(); }
    return ur as! i64, wtype::err_ok();
}

// ---- Wide 128-bit arithmetic ----

fn u64_add128(a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64) -> u64, u64 {
    let lo = a_lo + b_lo;
    let carry: u64 = if lo < a_lo { 1 } else { 0 };
    let hi = a_hi + b_hi + carry;
    return lo, hi;
}

fn u64_sub128(a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64) -> u64, u64 {
    let lo = a_lo - b_lo;
    let borrow: u64 = if a_lo < b_lo { 1 } else { 0 };
    let hi = a_hi - b_hi - borrow;
    return lo, hi;
}

fn u64_mul_wide_u(a: u64, b: u64) -> u64, u64 {
    let a0: u64 = a & 0xFFFFFFFF;
    let a1: u64 = a >> 32;
    let b0: u64 = b & 0xFFFFFFFF;
    let b1: u64 = b >> 32;

    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;

    let mid = (p00 >> 32) + (p01 & 0xFFFFFFFF) + (p10 & 0xFFFFFFFF);
    let lo = (p00 & 0xFFFFFFFF) | (mid << 32);
    let hi = p11 + (p01 >> 32) + (p10 >> 32) + (mid >> 32);
    return lo, hi;
}

fn i64_mul_wide_s(a: i64, b: i64) -> u64, u64 {
    let ua = a as! u64;
    let ub = b as! u64;
    var lo, hi = u64_mul_wide_u(ua, ub);
    if a < 0 { hi -= ub; }
    if b < 0 { hi -= ua; }
    return lo, hi;
}

// ---- Exact IEEE-754 Wasm float helpers ----

let CANON_F32_NAN: u32 = 0x7FC00000;
let CANON_F64_NAN: u64 = 0x7FF8000000000000;

fn f32_is_nan_bits(b: u32) -> bool {
    (b & 0x7F800000) == 0x7F800000 && (b & 0x007FFFFF) != 0
}

fn f64_is_nan_bits(b: u64) -> bool {
    (b & 0x7FF0000000000000) == 0x7FF0000000000000 && (b & 0x000FFFFFFFFFFFFF) != 0
}

fn f32_canon_nan(v: f32) -> u32 {
    let b = binary::bits_of_f32(v);
    if f32_is_nan_bits(b) { return CANON_F32_NAN; }
    return b;
}

fn f64_canon_nan(v: f64) -> u64 {
    let b = binary::bits_of_f64(v);
    if f64_is_nan_bits(b) { return CANON_F64_NAN; }
    return b;
}

fn f32_nearest_bits(bits: u32) -> u32 {
    if f32_is_nan_bits(bits) { return CANON_F32_NAN; }
    let x = binary::f32_of_bits(bits);
    if !is_finite(x) { return bits; }
    if x == 0.0 { return bits; }
    let f = floor(x);
    let diff = x - f;
    var res: f32 = f;
    if diff > 0.5 {
        res = f + 1.0;
    } else if diff == 0.5 {
        // ties to even
        let half = f * 0.5;
        if floor(half) != half {
            res = f + 1.0;
        }
    }
    return binary::bits_of_f32(copysign(res, x));
}

fn f64_nearest_bits(bits: u64) -> u64 {
    if f64_is_nan_bits(bits) { return CANON_F64_NAN; }
    let x = binary::f64_of_bits(bits);
    if !is_finite(x) { return bits; }
    if x == 0.0 { return bits; }
    let f = floor(x);
    let diff = x - f;
    var res: f64 = f;
    if diff > 0.5 {
        res = f + 1.0;
    } else if diff == 0.5 {
        let half = f * 0.5;
        if floor(half) != half {
            res = f + 1.0;
        }
    }
    return binary::bits_of_f64(copysign(res, x));
}

fn f32_min_bits(a_bits: u32, b_bits: u32) -> u32 {
    if f32_is_nan_bits(a_bits) || f32_is_nan_bits(b_bits) { return CANON_F32_NAN; }
    let a = binary::f32_of_bits(a_bits);
    let b = binary::f32_of_bits(b_bits);
    if a == 0.0 && b == 0.0 {
        if (a_bits & 0x80000000) != 0 || (b_bits & 0x80000000) != 0 { return 0x80000000; }
        return 0;
    }
    return if a < b { a_bits } else { b_bits };
}

fn f32_max_bits(a_bits: u32, b_bits: u32) -> u32 {
    if f32_is_nan_bits(a_bits) || f32_is_nan_bits(b_bits) { return CANON_F32_NAN; }
    let a = binary::f32_of_bits(a_bits);
    let b = binary::f32_of_bits(b_bits);
    if a == 0.0 && b == 0.0 {
        if (a_bits & 0x80000000) != 0 && (b_bits & 0x80000000) != 0 { return 0x80000000; }
        return 0;
    }
    return if a > b { a_bits } else { b_bits };
}

fn f64_min_bits(a_bits: u64, b_bits: u64) -> u64 {
    if f64_is_nan_bits(a_bits) || f64_is_nan_bits(b_bits) { return CANON_F64_NAN; }
    let a = binary::f64_of_bits(a_bits);
    let b = binary::f64_of_bits(b_bits);
    if a == 0.0 && b == 0.0 {
        let sign: u64 = 0x8000000000000000;
        if (a_bits & sign) != 0 || (b_bits & sign) != 0 { return sign; }
        return 0;
    }
    return if a < b { a_bits } else { b_bits };
}

fn f64_max_bits(a_bits: u64, b_bits: u64) -> u64 {
    if f64_is_nan_bits(a_bits) || f64_is_nan_bits(b_bits) { return CANON_F64_NAN; }
    let a = binary::f64_of_bits(a_bits);
    let b = binary::f64_of_bits(b_bits);
    if a == 0.0 && b == 0.0 {
        let sign: u64 = 0x8000000000000000;
        if (a_bits & sign) != 0 && (b_bits & sign) != 0 { return sign; }
        return 0;
    }
    return if a > b { a_bits } else { b_bits };
}

// ---- Float to integer conversions (trapping & saturating) ----

fn i32_trunc_f32_s(bits: u32) -> i32, wtype::Error {
    if f32_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x: f64 = binary::f32_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < -2147483648.0 || t >= 2147483648.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return (t as! i64) as! i32, wtype::err_ok();
}

fn i32_trunc_f32_u(bits: u32) -> u32, wtype::Error {
    if f32_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x: f64 = binary::f32_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < 0.0 || t >= 4294967296.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return (t as! i64) as! u32, wtype::err_ok();
}

fn i32_trunc_f64_s(bits: u64) -> i32, wtype::Error {
    if f64_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x = binary::f64_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < -2147483648.0 || t >= 2147483648.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return (t as! i64) as! i32, wtype::err_ok();
}

fn i32_trunc_f64_u(bits: u64) -> u32, wtype::Error {
    if f64_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x = binary::f64_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < 0.0 || t >= 4294967296.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return (t as! i64) as! u32, wtype::err_ok();
}

fn i64_trunc_f64_s_val(x: f64) -> i64 {
    // x is already checked finite and in [-2^63, 2^63)
    if x <= -9223372036854775808.0 {
        return (0x8000000000000000 as u64) as! i64;
    }
    return x as! i64;
}

fn u64_trunc_f64_u_val(x: f64) -> u64 {
    // x is already checked finite and in [0, 2^64)
    if x >= 9223372036854775808.0 {
        let sub = x - 9223372036854775808.0;
        return ((sub as! u64) + 0x8000000000000000);
    }
    return x as! u64;
}

fn i64_trunc_f32_s(bits: u32) -> i64, wtype::Error {
    if f32_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x: f64 = binary::f32_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < -9223372036854775808.0 || t >= 9223372036854775808.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return i64_trunc_f64_s_val(t), wtype::err_ok();
}

fn i64_trunc_f32_u(bits: u32) -> u64, wtype::Error {
    if f32_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x: f64 = binary::f32_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < 0.0 || t >= 18446744073709551616.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return u64_trunc_f64_u_val(t), wtype::err_ok();
}

fn i64_trunc_f64_s(bits: u64) -> i64, wtype::Error {
    if f64_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x = binary::f64_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < -9223372036854775808.0 || t >= 9223372036854775808.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return i64_trunc_f64_s_val(t), wtype::err_ok();
}

fn i64_trunc_f64_u(bits: u64) -> u64, wtype::Error {
    if f64_is_nan_bits(bits) { return 0, wtype::err_trap(wtype::TrapCode.InvalidConversionToInteger, "invalid conversion to integer"); }
    let x = binary::f64_of_bits(bits);
    if !is_finite(x) { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    let t = trunc(x);
    if t < 0.0 || t >= 18446744073709551616.0 { return 0, wtype::err_trap(wtype::TrapCode.IntegerOverflow, "integer overflow"); }
    return u64_trunc_f64_u_val(t), wtype::err_ok();
}

// Saturating truncations
fn i32_trunc_sat_f64_s(x: f64) -> i32 {
    if is_nan(x) { return 0; }
    if x <= -2147483648.0 { return -2147483648; }
    if x >= 2147483647.0 { return 2147483647; }
    return (trunc(x) as! i64) as! i32;
}

fn i32_trunc_sat_f64_u(x: f64) -> u32 {
    if is_nan(x) || x <= 0.0 { return 0; }
    if x >= 4294967295.0 { return 4294967295; }
    return (trunc(x) as! i64) as! u32;
}

fn i64_trunc_sat_f64_s(x: f64) -> i64 {
    if is_nan(x) { return 0; }
    if x <= -9223372036854775808.0 { return (0x8000000000000000 as u64) as! i64; }
    if x >= 9223372036854775808.0 { return 0x7FFFFFFFFFFFFFFF; }
    return i64_trunc_f64_s_val(trunc(x));
}

fn i64_trunc_sat_f64_u(x: f64) -> u64 {
    if is_nan(x) || x <= 0.0 { return 0; }
    if x >= 18446744073709551616.0 { return 0xFFFFFFFFFFFFFFFF; }
    return u64_trunc_f64_u_val(trunc(x));
}
