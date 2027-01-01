// Vector instructions. In most functions that have them, a v128 is one value
// in a float register, and nearly every instruction is one AVX instruction.
// Compilers also copy pairs of numbers as vectors. Functions that do no more
// than that have two i64 values instead.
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
const BIG: i64 = 1 << 40; // for 64 bits
const BACK: i64 = 1 << 41; // the result is where the second operand usually is
const BY: i64 = 1 << 42; // a shift by the byte that follows. Its opcode goes on above this
const MOVE: i64 = 0x10010;
const INSERT: i64 = 0x2030122 | BIG; // the upper half
const CLEAR: i64 = 0x1016e | BIG; // a number and a half of 0
const DWORDS: i64 = 0x10170;
const ALL: i64 = -1;
const NAN: i64 = 0x40100c2; const LESS: i64 = 0x20100c2; // and the same for f64
fn num(v: i64) -> i64 { return iconst(I64, v); }
fn lane(code: i64, a: i64, b: i64) -> i64 { return gvn_find(LANES, V128, 64, a, b, 0, code); }
fn part(code: i64, ty: i64, bits: i64, v: i64) -> i64 { return gvn_find(LANES, ty, bits, 0, v, 0, code); }
fn with(code: i64, byte: i64) -> i64 { return code | ((byte + 1) << 24); }
// The same number in every lane of 8, 16, 32 or 64 bits.
fn every(bits: i64, v: i64) -> i64 {
    let ones: i64 = if bits == 8 { 0x0101010101010101 } else if bits == 16 { 0x0001000100010001 } else if bits == 32 { 0x0000000100000001 } else { 1 };
    let x = ones * (v & (if bits == 64 { ALL } else { (1 << bits) - 1 }));
    return wide(x, x);
}
fn none() -> i64 { return wide(0, 0); }
fn both(a: i64, b: i64) -> i64 { return lane(0x101db, a, b); }
fn either(a: i64, b: i64) -> i64 { return lane(0x101eb, a, b); }
fn differ(a: i64, b: i64) -> i64 { return lane(0x101ef, a, b); }
fn invert(v: i64) -> i64 {
    let ones = every(8, 255);
    return if ins[v].op == LANES && ins[v].imm == 0x101ef && ins[v].b == ones { ins[v].a } else { differ(v, ones) };
}
fn add(a: i64, b: i64) -> i64 { return lane(0x101d4, a, b); }
fn code(op: i64) -> i64 { return if op >= 35 && op <= 250 { CODES[op - 35] } else { 0 }; }

// One vector of two numbers, and its halves.
fn joined(lo: i64, hi: i64) -> i64 {
    if is_const(lo) && is_const(hi) { return wide(ins[lo].imm, ins[hi].imm); }
    let x = if is_const(lo) { wide(ins[lo].imm, 0) } else { lane(CLEAR, 0, lo) };
    return if lo == hi { lane(0x20159, 0, x) } else if is_const(hi) && ins[hi].imm == 0 { x } else { lane(INSERT, x, hi) };
}
recursive fn half_of(v: i64, k: i64) -> i64 {
    let x .= ins[v];
    if x.op == PAIR { return if k == 0 { x.a } else { x.b }; }
    if x.op == CONST { return num(twos[x.imm + k]); }
    if x.op == LANES && x.imm == INSERT { return if k == 1 { x.b } else { half_of(x.a, 0) }; }
    if x.op == LANES && x.imm == CLEAR { return if k == 0 { x.b } else { num(0) }; }
    return part(if k == 0 { 0x1017e | BIG | BACK } else { 0x2030116 | BIG | BACK }, I64, 64, v);
}
fn same_lanes(bits: i64, x: i64) -> i64 {
    if is_const(x) { return every(bits, ins[x].imm); }
    if ins[x].ty == F32 { return lane(0x20118, 0, x); }
    if ins[x].ty == F64 { return lane(0x10312, 0, x); }
    if bits == 64 { return joined(x, x); }
    return lane(if bits == 8 { 0x20178 } else if bits == 16 { 0x20179 } else { 0x20158 }, 0, lane(0x1016e, 0, x));
}
fn get_lane(v: i64, ty: i64, bits: i64, k: i64) -> i64 {
    if ty == F32 || ty == F64 { return part(if k == 0 { MOVE } else { with(DWORDS, if ty == F64 { 0xee } else { k }) }, ty, 64, v); }
    if bits == 64 { return half_of(v, k); }
    if bits == 32 && k == 0 { return part(0x1017e | BACK, ty, 32, v); }
    return part(with(if bits == 8 { 0x30114 | BACK } else if bits == 16 { 0x101c5 } else { 0x30116 | BACK }, k), ty, bits, v);
}
fn set_lane(v: i64, bits: i64, k: i64, x: i64) -> i64 {
    if ins[x].ty == F32 { return lane(with(0x30121, k << 4), v, x); }
    if ins[x].ty == F64 { return lane(if k == 0 { 0x10310 } else { 0x10114 }, v, x); }
    return lane(with(if bits == 8 { 0x30120 } else if bits == 16 { 0x101c4 } else if bits == 32 { 0x30122 } else { 0x30122 | BIG }, k), v, x);
}
// Shifts lanes of 8 << k bits left, right with their sign (1) or right (2).
recursive fn shift(k: i64, how: i64, a: i64, n: i64) -> i64 {
    if k == 3 && how == 1 {
        let sign = lane(0x20137, none(), a);
        return either(shift(3, 2, a, n), shift(3, 0, sign, arith(4, true, num(64), n)));
    }
    if is_const(n) {
        if ins[n].imm == 0 { return a; }
        if ins[n].imm > 63 { return none(); }
        return lane(with(0x10170 + k, ins[n].imm) | BY | ((6 - how * 2) << 44), 0, a);
    }
    let codes: i64[9] = [0x101f1, 0x101e1, 0x101d1, 0x101f2, 0x101e2, 0x101d2, 0x101f3, 0, 0x101d3];
    return lane(codes[k * 3 - 3 + how], a, lane(CLEAR, 0, n));
}
fn down(v: i64, by: i64) -> i64 { return shift(3, 2, v, num(by)); }
// Lanes of 8 bits: as 16 bits, without what comes from the lane beside.
fn shift_bytes(how: i64, a: i64, n: i64) -> i64 {
    let r = both(shift(1, if how == 0 { 0 } else { 2 }, a, n), same_lanes(8, arith(if how == 0 { 13 } else { 15 }, true, num(255), n)));
    if how != 1 { return r; }
    let sign = same_lanes(8, arith(15, true, num(128), n));
    return lane(code(113), differ(r, sign), sign);
}
// The smaller or larger numbers as Wasm wants them: -0 is below 0, and any NaN gives one.
fn extreme(least: bool, k: i64, a: i64, b: i64) -> i64 {
    let op = 0x1005e + k - (if least { 1 } else { -1 });
    let x = lane(op, a, b); let y = lane(op, b, a);
    let other = differ(x, y);
    let r = if least { either(x, y) } else { lane(0x1005c + k, either(x, other), other) };
    let nan = lane(NAN + k, r, r);
    return both(either(r, nan), invert(if k > 0 { shift(3, 2, nan, num(13)) } else { shift(2, 2, nan, num(10)) }));
}
// The products of the lower 32 bits of both halves, without signs.
fn times32(a: i64, b: i64) -> i64 { return lane(0x101f4, a, b); }
recursive fn simple(op: i64, a: i64, b: i64) -> i64 {
    if op == 77 { return invert(a); }
    if op == 78 { return both(a, b); }
    if op == 79 { return lane(0x101df, b, a); }
    if op == 80 { return either(a, b); }
    if op == 81 { return differ(a, b); }
    if op >= 35 && op <= 64 {
        let k = (op - 35) % 10; let first = op - k;
        if k == 0 || k == 4 { return lane(code(op), a, b); }
        if k == 1 { return invert(simple(first, a, b)); }
        if k == 2 { return simple(first + 4, b, a); }
        if k == 6 || k == 8 { return invert(simple(first + 4, if k == 6 { a } else { b }, if k == 6 { b } else { a })); }
        if k == 3 || k == 5 { return invert(if k == 3 { simple(first + 7, b, a) } else { simple(first + 7, a, b) }); }
        if k == 9 { return simple(first + 7, b, a); }
        // a <= b if a is the smaller one
        let least: i64 = if first == 35 { 119 } else if first == 45 { 151 } else { 183 };
        return simple(first, simple(least, a, b), a);
    }
    if op == 68 || op == 70 || op == 74 || op == 76 { return simple(op - 1, b, a); }
    if op == 215 { return invert(simple(214, a, b)); }
    if op == 216 { return simple(217, b, a); }
    if op == 218 { return invert(simple(217, a, b)); }
    if op == 219 { return invert(simple(217, b, a)); }
    if op == 97 { return lane(code(113), none(), a); }
    if op == 129 { return lane(code(145), none(), a); }
    if op == 161 { return lane(code(177), none(), a); }
    if op == 193 { return lane(0x101fb, none(), a); }
    if op == 192 { let s = lane(0x20137, none(), a); return lane(0x101fb, differ(a, s), s); }
    if op == 206 { return add(a, b); }
    if op == 209 { return lane(0x101fb, a, b); }
    if op == 213 {
        let cross = add(times32(down(a, 32), b), times32(a, down(b, 32)));
        return add(times32(a, b), shift(3, 0, cross, num(32)));
    }
    if op == 98 {
        // How many bits each number below 16 has
        let bits = wide(0x0302020102010100, 0x0403030203020201); let low = every(8, 15);
        return lane(code(110), lane(0x20100, bits, both(a, low)), lane(0x20100, bits, both(down(a, 4), low)));
    }
    if op == 124 { return lane(0x20104, every(8, 1), a); }
    if op == 125 { return lane(0x20104, a, every(8, 1)); }
    if op == 126 { return lane(code(186), a, every(16, 1)); }
    if op == 127 { return lane(code(174), both(a, every(32, 0xffff)), shift(2, 2, a, num(16))); }
    // The one product that is too large is 1 in this format.
    if op == 130 { let r = lane(code(op), a, b); return differ(r, lane(0x10175, r, every(16, 0x8000))); }
    if op == 224 { return both(a, every(32, 0x7fffffff)); }
    if op == 225 { return differ(a, every(32, 1 << 31)); }
    if op == 236 { return both(a, every(64, (1 << 63) - 1)); }
    if op == 237 { return differ(a, every(64, 1 << 63)); }
    if op == 232 || op == 233 { return extreme(op == 232, 0, a, b); }
    if op == 244 || op == 245 { return extreme(op == 244, 0x100, a, b); }
    if op == 234 || op == 235 || op == 246 || op == 247 { return lane(code(op), b, a); }
    if op == 94 { return lane(0x1015a, 0, a); }
    if op == 95 { return lane(0x1005a, 0, a); }
    if op == 254 { return lane(0x102e6, 0, a); }
    let high = every(64, 0x4330000000000000); // 2^52, for numbers in its lowest bits
    if op == 255 { return lane(0x1015c, either(extended(137 + 64, a, false), high), high); }
    if op == 252 { return lane(0x101e6, 0, lane(0x1015d, both(a, lane(0x10101c2, a, a)), every(64, 0x41dfffffffc00000))); }
    if op == 253 {
        let x = lane(0x1015d, lane(0x1015f, a, none()), every(64, 0x41efffffffe00000));
        return lane(with(0x100c6, 0x88), lane(0x10158, lane(with(0x30109, 3), 0, x), high), none());
    }
    if op == 251 {
        // Both parts of 16 bits are exact, so only their sum is rounded.
        let upper = lane(0x10059, lane(0x1005b, 0, shift(2, 2, a, num(16))), every(32, 0x47800000));
        return lane(0x10058, upper, lane(0x1005b, 0, both(a, every(32, 0xffff))));
    }
    if op == 248 {
        let x = both(a, lane(0x10100c2, a, a));
        return differ(lane(0x1025b, 0, x), lane(0x30100c2, every(32, 0x4f000000), x));
    }
    if op == 249 {
        // What is 2^31 or more is converted without that.
        let x = lane(0x1005f, a, none()); let limit = every(32, 0x4f000000);
        let large = lane(0x30100c2, limit, x);
        let rest = both(lane(0x1005c, x, limit), large);
        let y = differ(lane(0x1025b, 0, rest), lane(0x30100c2, limit, rest));
        return either(either(lane(0x1025b, 0, both(x, invert(large))), y), both(large, every(32, 1 << 31)));
    }
    if op == 101 { return lane(0x10163, a, b); }
    if op == 102 { return lane(0x10167, a, b); }
    if op == 133 { return lane(0x1016b, a, b); }
    if op == 134 { return lane(0x2012b, a, b); }
    let c = code(op);
    if c == 0 { fail("unsupported vector instruction", op); }
    // Those with one operand
    if b == 0 { return lane(c, 0, a); }
    return lane(c, a, b);
}
// Wider lanes from the lower half of a vector, or its upper half.
fn extended(op: i64, v: i64, upper: bool) -> i64 {
    let k = (op - 135) / 32; // 8, 16 or 32 bits to twice that
    return lane((if ((op - 135) & 31) < 2 { 0x20120 } else { 0x20130 }) + (if k == 0 { 0 } else if k == 1 { 3 } else { 5 }), 0, if upper { lane(with(DWORDS, 0xee), 0, v) } else { v });
}
// Bytes of two vectors, as i8x16.shuffle numbers them.
fn shuffled(first: i64, second: i64, lo: i64, hi: i64) -> i64 {
    var a = first; var b = second;
    var at: i64[16] = [0; 16];
    var from: i64 = 0; var whole4 = true; var row = true;
    for i in 16 {
        at[i] = ((if i < 8 { lo } else { hi }) >> ((i & 7) * 8)) & 255;
        if a == b { at[i] &= 15; }
        from |= 1 << (at[i] / 16);
    }
    if from == 2 { a = b; from = 1; for i in 16 { at[i] -= 16; } }
    var words: i64 = 0; var sides: i64 = 0;
    for i in 16 {
        if at[i] != at[0] + i { row = false; }
        if at[i] != at[i & 12] + (i & 3) || (at[i & 12] & 3) != 0 { whole4 = false; }
        if (i & 3) == 0 { words |= ((at[i] / 4) & 3) << (i / 2); sides |= (at[i] / 16) << (i / 4); }
    }
    if row { return if at[0] == 0 { a } else { lane(with(0x3010f, at[0]), b, a) }; }
    if from < 3 {
        if whole4 { return lane(with(DWORDS, words), 0, a); }
    } else if whole4 {
        if sides == 12 { return lane(with(0x100c6, words), a, b); }
        if sides == 3 { return lane(with(0x100c6, words), b, a); }
        if sides == 10 && words == 0x50 { return lane(0x10014, a, b); }
        if sides == 10 && words == 0xfa { return lane(0x10015, a, b); }
    }
    var r: i64 = 0;
    for k in 2 {
        if ((from >> k) & 1) == 0 { continue; }
        var m: i64[2] = [0, 0];
        for i in 16 { m[i / 8] |= (if at[i] / 16 == k { at[i] & 15 } else { 128 }) << ((i & 7) * 8); }
        let x = lane(0x20100, if k == 0 { a } else { b }, wide(m[0], m[1]));
        r = if r == 0 { x } else { either(r, x) };
    }
    return r;
}
// Whether every byte is 0 or 255.
recursive fn is_mask(v: i64) -> bool {
    if ins[v].op != LANES { return false; }
    let c = ins[v].imm & 0xffffff; let op = c & 255;
    if c == 0x101db || c == 0x101eb { return is_mask(ins[v].a) && is_mask(ins[v].b); }
    if c == 0x101ef { return ins[v].b == every(8, 255) && is_mask(ins[v].a); }
    return (c >> 8) < 0x102 && op == 0xc2 || (c >> 8) == 0x101 && (op >= 0x64 && op <= 0x66 || op >= 0x74 && op <= 0x76) || c == 0x20129 || c == 0x20137;
}
// The bits of a where c has ones, others of b.
fn choice(a: i64, b: i64, c: i64) -> i64 {
    if is_mask(c) { return gvn_find(LANES, V128, 64, b, a, c, 0x3014c); }
    return differ(both(differ(a, b), c), b);
}
// The highest bit of every lane.
fn high_bits(v: i64, bits: i64) -> i64 {
    let x = if bits == 16 { lane(0x10163, v, none()) } else { v };
    return part(if bits <= 16 { 0x101d7 } else if bits == 32 { 0x10050 } else { 0x10150 }, I32, 128 / bits, x);
}
