// Vector instructions. A v128 is two i64 values, and nearly every instruction
// works on each half alone: one AVX instruction, or a few.
import std;
import wasm;
import scan;
import ir;
import fold;

// Codes for instructions 35 to 250: opcode, prefix, map, and 1 more than the
// byte that follows. 0 if it takes more than one.
let CODES: u32[216] = [
    0x10174, 0, 0, 0, 0x10164, 0, 0, 0, 0, 0, 0x10175, 0, 0, 0, 0x10165, 0, 0, 0, 0, 0, 0x10176, 0, 0, 0, 0x10166, 0,
    0, 0, 0, 0, 0x10100c2, 0x50100c2, 0x20100c2, 0, 0x30100c2, 0, 0x10101c2, 0x50101c2, 0x20101c2, 0, 0x30101c2, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x2011c, 0, 0, 0, 0, 0, 0, 0xb030108, 0xa030108, 0xc030108,
    0x9030108, 0, 0, 0, 0x101fc, 0x101ec, 0x101dc, 0x101f8, 0x101e8, 0x101d8, 0xb030109, 0xa030109, 0x20138, 0x101da,
    0x2013c, 0x101de, 0xc030109, 0x101e0, 0, 0, 0, 0, 0x2011d, 0, 0x2010b, 0, 0, 0, 0, 0, 0, 0, 0, 0x101f1, 0x101e1,
    0x101d1, 0x101fd, 0x101ed, 0x101dd, 0x101f9, 0x101e9, 0x101d9, 0x9030109, 0x101d5, 0x101ea, 0x2013a, 0x101ee,
    0x2013e, 0, 0x101e3, 0, 0, 0, 0, 0x2011e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x101f2, 0x101e2, 0x101d2, 0x101fe, 0, 0,
    0x101fa, 0, 0, 0, 0x20140, 0x20139, 0x2013b, 0x2013d, 0x2013f, 0x101f5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x20129, 0, 0, 0x20137, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10051, 0x10058,
    0x1005c, 0x10059, 0x1005e, 0, 0, 0x1005d, 0x1005f, 0, 0, 0, 0x10151, 0x10158, 0x1015c, 0x10159, 0x1015e, 0, 0,
    0x1015d, 0x1015f, 0, 0, 0x1005b
];
const ALL: i64 = -1;
fn lane(code: i64, a: i64, b: i64) -> i64 { return gvn_find(LANES, I64, 64, a, b, 0, code); }
fn all64(op: i64, a: i64, b: i64) -> i64 { return arith(op, true, a, b); }
fn num(v: i64) -> i64 { return iconst(I64, v); }
fn invert(v: i64) -> i64 { return all64(12, v, num(ALL)); }
fn both(a: i64, b: i64) -> i64 { return all64(10, a, b); }
fn either(a: i64, b: i64) -> i64 { return all64(11, a, b); }
fn up(v: i64, by: i64) -> i64 { return all64(13, v, num(by)); }
fn down(v: i64, by: i64) -> i64 { return all64(15, v, num(by)); }
// The same number in every lane of 8, 16, 32 or 64 bits.
fn every(bits: i64, v: i64) -> i64 {
    let ones: i64 = if bits == 8 { 0x0101010101010101 } else if bits == 16 { 0x0001000100010001 } else if bits == 32 { 0x0000000100000001 } else { 1 };
    return num(ones * (v & (if bits == 64 { ALL } else { (1 << bits) - 1 })));
}
fn code(op: i64) -> i64 { return if op >= 35 && op <= 250 { CODES[op - 35] } else { 0 }; }
// Shifts of 8-bit lanes: of the whole half, without what comes from other lanes.
fn shift_bytes(op: i64, a: i64, n: i64) -> i64 {
    let kept = if op == 107 { both(all64(13, num(255), n), num(255)) } else { all64(15, num(255), n) };
    let r = both(all64(if op == 107 { 13 } else { 15 }, a, n), all64(5, kept, num(0x0101010101010101)));
    if op != 108 { return r; }
    let sign = all64(5, all64(15, num(128), n), num(0x0101010101010101));
    return lane(code(113), all64(12, r, sign), sign);
}
// The smaller or larger numbers as Wasm wants them: -0 is below 0, and any NaN gives one.
fn extreme(least: bool, wide: bool, a: i64, b: i64) -> i64 {
    let k: i64 = if wide { 0x100 } else { 0 };
    let x = lane(0x1005e + k - (if least { 1 } else { -1 }), a, b); let y = lane(0x1005e + k - (if least { 1 } else { -1 }), b, a);
    let differ = all64(12, x, y);
    let r = if least { either(x, y) } else { lane(0x1005c + k, either(x, differ), differ) };
    let nan = lane(0x40100c2 + k, r, r);
    let shift = num(if wide { 13 } else { 10 });
    return both(either(r, nan), invert(if wide { all64(15, nan, shift) } else { lane(code(173), nan, shift) }));
}
// What an instruction does with one half of its operands. The second operand
// of a shift is the count.
recursive fn half(op: i64, a: i64, b: i64) -> i64 {
    if op == 77 { return invert(a); }
    if op >= 78 && op <= 81 { return all64(if op < 80 { 10 } else { op - 69 }, a, if op == 79 { invert(b) } else { b }); }
    if op >= 35 && op <= 64 {
        let k = (op - 35) % 10; let first = op - k;
        if k == 0 || k == 4 { return lane(code(op), a, b); }
        if k == 1 { return invert(half(first, a, b)); }
        if k == 2 { return half(first + 4, b, a); }
        if k == 6 || k == 8 { return invert(half(first + 4, if k == 6 { a } else { b }, if k == 6 { b } else { a })); }
        if k == 3 || k == 5 { return invert(if k == 3 { half(first + 7, b, a) } else { half(first + 7, a, b) }); }
        if k == 9 { return half(first + 7, b, a); }
        // a <= b if a is the smaller one
        let least: i64 = if first == 35 { 119 } else if first == 45 { 151 } else { 183 };
        return half(first, half(least, a, b), a);
    }
    if op == 68 || op == 70 || op == 74 || op == 76 { return half(op - 1, b, a); }
    if op == 215 { return invert(half(214, a, b)); }
    if op == 216 { return half(217, b, a); }
    if op == 218 { return invert(half(217, a, b)); }
    if op == 219 { return invert(half(217, b, a)); }
    if op == 97 { return lane(code(113), num(0), a); }
    if op == 129 { return lane(code(145), num(0), a); }
    if op == 161 { return lane(code(177), num(0), a); }
    if op == 193 { return all64(4, num(0), a); }
    if op == 192 { let s = all64(14, a, num(63)); return all64(4, all64(12, a, s), s); }
    if op == 206 { return all64(3, a, b); }
    if op == 209 { return all64(4, a, b); }
    if op == 213 { return all64(5, a, b); }
    if op >= 203 && op <= 205 { return all64(op - 190, a, b); }
    if op >= 107 && op <= 109 { return shift_bytes(op, a, b); }
    if op == 98 {
        let x = all64(4, a, both(down(a, 1), num(0x5555555555555555)));
        let y = all64(3, both(x, num(0x3333333333333333)), both(down(x, 2), num(0x3333333333333333)));
        return both(all64(3, y, down(y, 4)), num(0x0f0f0f0f0f0f0f0f));
    }
    if op == 124 { return lane(0x20104, every(8, 1), a); }
    if op == 125 { return lane(0x20104, a, every(8, 1)); }
    if op == 126 { return lane(code(186), a, every(16, 1)); }
    if op == 127 { return lane(code(174), both(a, every(32, 0xffff)), lane(code(173), a, num(16))); }
    // The one product that is too large is 1 in this format.
    if op == 130 { let r = lane(code(op), a, b); return all64(12, r, lane(0x10175, r, every(16, 0x8000))); }
    if op == 224 { return both(a, every(32, 0x7fffffff)); }
    if op == 225 { return all64(12, a, every(32, 1 << 31)); }
    if op == 236 { return both(a, num((1 << 63) - 1)); }
    if op == 237 { return all64(12, a, num(1 << 63)); }
    if op == 232 || op == 233 { return extreme(op == 232, false, a, b); }
    if op == 244 || op == 245 { return extreme(op == 244, true, a, b); }
    if op == 234 || op == 235 || op == 246 || op == 247 { return lane(code(op), b, a); }
    if op == 251 {
        // Both parts of 16 bits are exact, so only their sum is rounded.
        let high = lane(0x10059, lane(0x1005b, 0, lane(code(173), a, num(16))), every(32, 0x47800000));
        return lane(0x10058, high, lane(0x1005b, 0, both(a, every(32, 0xffff))));
    }
    if op == 248 {
        let x = both(a, lane(0x10100c2, a, a));
        return all64(12, lane(0x1025b, 0, x), lane(0x30100c2, every(32, 0x4f000000), x));
    }
    if op == 249 {
        // What is 2^31 or more is converted without that.
        let x = lane(0x1005f, a, num(0)); let limit = every(32, 0x4f000000);
        let large = lane(0x30100c2, limit, x);
        let rest = both(lane(0x1005c, x, limit), large);
        let y = all64(12, lane(0x1025b, 0, rest), lane(0x30100c2, limit, rest));
        return either(either(lane(0x1025b, 0, both(x, invert(large))), y), both(large, every(32, 1 << 31)));
    }
    let c = code(op);
    if c == 0 { fail("unsupported vector instruction", op); }
    // Those with one operand
    if b == 0 { return lane(c, 0, a); }
    return lane(c, a, b);
}
// Wider lanes from the lower part of a half, or its upper part.
fn extended(op: i64, v: i64, upper: bool) -> i64 {
    let k = (op - 135) / 32; // 8, 16 or 32 bits to twice that
    return lane((if ((op - 135) & 31) < 2 { 0x20120 } else { 0x20130 }) + (if k == 0 { 0 } else if k == 1 { 3 } else { 5 }), 0, if upper { down(v, 32) } else { v });
}
// The lower half of a register after its halves were packed into smaller lanes.
fn packed_half(op: i64, v: i64) -> i64 {
    return lane(if op == 101 { 0x10163 } else if op == 102 { 0x10167 } else if op == 133 { 0x1016b } else { 0x2012b }, v, v);
}
fn narrowed(op: i64, lo: i64, hi: i64) -> i64 { return either(both(packed_half(op, lo), num(0xffffffff)), up(packed_half(op, hi), 32)); }
// Bytes of the two halves of a vector, by the lower four bits of each byte of
// `which`, or 0 if its highest is set.
fn chosen(lo: i64, hi: i64, which: i64) -> i64 { return gvn_find(CHOOSE, I64, 64, lo, hi, which, 0); }
// Eight bytes of four halves, as i8x16.shuffle numbers them.
fn shuffled(h: i64[4], which: i64) -> i64 {
    let first = which & 255;
    if which - first * 0x0101010101010101 == 0x0706050403020100 {
        let x = h[first / 8]; let by = (first % 8) * 8;
        return if by == 0 { x } else { either(down(x, by), up(h[first / 8 + 1], 64 - by)) };
    }
    var r: i64 = 0;
    for k in 2 {
        var m: i64 = 0; var any = false;
        for i in 8 {
            let x = (which >> (i * 8)) & 255;
            if x / 16 == k { any = true; m |= (x & 15) << (i * 8); } else { m |= 128 << (i * 8); }
        }
        if !any { continue; }
        let part = chosen(h[k * 2], h[k * 2 + 1], num(m));
        r = if r == 0 { part } else { either(r, part) };
    }
    return r;
}
fn high_bits(v: i64, bits: i64) -> i64 { return gvn_find(GATHER, I64, 64 / bits, v, every(bits, 1 << (bits - 1)), 0, 0); }
