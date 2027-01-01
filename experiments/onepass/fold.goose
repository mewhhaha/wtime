// Makes values: folds what is known, and gives every operation one form.
import std;
import wasm;
import ir;
import range;

// Integer operations of two constants. The kinds are numbered like the i32
// opcodes from 0x67 on.
fn eval(k: i64, wide: bool, x: i64, y: i64) -> i64, bool {
    let n: i64 = if wide { 64 } else { 32 };
    let s = y & (n - 1);
    let ux = x as! u64; let uy = y as! u64;
    let sx = if wide { x } else { sext32(x) };
    let sy = if wide { y } else { sext32(y) };
    var r: i64 = 0;
    if k == 0 { r = if x == 0 { n } else { clz(ux) - (64 - n) }; }
    else if k == 1 { r = if x == 0 { n } else { ctz(ux) }; }
    else if k == 3 { r = (ux + uy) as! i64; }
    else if k == 4 { r = (ux - uy) as! i64; }
    else if k == 5 { r = (ux * uy) as! i64; }
    else if k == 7 { if y == 0 { return 0, false; } r = (ux / uy) as! i64; }
    else if k == 9 { if y == 0 { return 0, false; } r = (ux % uy) as! i64; }
    else if k == 6 || k == 8 {
        if y == 0 || sx < 0 || sy < 0 { return 0, false; }
        r = if k == 6 { sx / sy } else { sx % sy };
    }
    else if k == 10 { r = x & y; }
    else if k == 11 { r = x | y; }
    else if k == 12 { r = x ^ y; }
    else if k == 13 { r = (ux << (s as! u64)) as! i64; }
    else if k == 14 { r = sx >> s; }
    else if k == 15 { r = (ux >> (s as! u64)) as! i64; }
    else if k == 16 || k == 17 {
        let l = if k == 16 { s } else { (n - s) & (n - 1) };
        r = x;
        if l != 0 { r = ((ux << (l as! u64)) | (ux >> ((n - l) as! u64))) as! i64; }
    }
    else { return 0, false; }
    return if wide { r } else { r & 0xffffffff }, true;
}
fn eval_cmp(k: i64, wide: bool, x: i64, y: i64) -> bool {
    let ux = x as! u64; let uy = y as! u64;
    let sx = if wide { x } else { sext32(x) };
    let sy = if wide { y } else { sext32(y) };
    if k == 0 { return x == 0; }
    if k == 1 { return x == y; }
    if k == 2 { return x != y; }
    if k == 3 { return sx < sy; }
    if k == 4 { return ux < uy; }
    if k == 5 { return sx > sy; }
    if k == 6 { return ux > uy; }
    if k == 7 { return sx <= sy; }
    if k == 8 { return ux <= uy; }
    if k == 9 { return sx >= sy; }
    return ux >= uy;
}

recursive fn compare(kind: i64, wide: bool, x: i64, y: i64) -> i64 {
    var k = kind; var a = x; var b = y;
    let base: i64 = if wide { 0x50 } else { 0x45 };
    if is_const(a) && (k == 0 || is_const(b)) { return iconst(I32, if eval_cmp(k, wide, ins[a].imm, ins[b].imm) { 1 } else { 0 }); }
    if k == 0 {
        let o: i64 = ins[a].op;
        // The opposite of a comparison is a comparison.
        if (o >= 0x46 && o <= 0x4f) || (o >= 0x51 && o <= 0x5a) {
            let w = o >= 0x51;
            let flip: i64[11] = [0, 2, 1, 9, 10, 7, 8, 5, 6, 3, 4];
            return compare(flip[o - (if w { 0x50 } else { 0x45 })], w, ins[a].a, ins[a].b);
        }
        return if decide(1, wide, a, 0) == 0 { iconst(I32, 0) } else { gvn_find(base, I32, 1, a, 0, 0, 0) };
    }
    if a == b { return iconst(I32, if k == 1 || k >= 7 { 1 } else { 0 }); }
    if is_const(a) || (k >= 5 && k <= 8 && !is_const(b)) {
        let t = a; a = b; b = t;
        let swap: i64[11] = [0, 1, 2, 5, 6, 3, 4, 9, 10, 7, 8];
        k = swap[k];
    }
    let limit: i64 = if wide { 63 } else { 31 };
    let ba: i64 = ins[a].bits; let bb: i64 = ins[b].bits;
    if k >= 3 && (k & 1) == 1 && ba <= limit && bb <= limit { k += 1; }
    if is_const(b) {
        let v = ins[b].imm;
        if k >= 1 && k <= 2 {
            if v == 0 {
                if k == 1 { return compare(0, wide, a, 0); }
                if ba <= 1 { return a; }
            }
            if ba < bb { return iconst(I32, if k == 2 { 1 } else { 0 }); }
        }
        if ba < bb && (k & 1) == 0 && k >= 4 { return iconst(I32, if k == 4 || k == 8 { 1 } else { 0 }); }
        // A number that can't be negative against one that is.
        if bb > limit && ba <= limit && k >= 3 && (k & 1) == 1 { return iconst(I32, if k == 5 || k == 9 { 1 } else { 0 }); }
        if v == 0 && k == 4 { return iconst(I32, 0); }
        if v == 0 && k == 10 { return iconst(I32, 1); }
        if v == 0 && k == 6 { return compare(2, wide, a, b); }
        if v == 0 && k == 8 { return compare(0, wide, a, 0); }
    }
    let known = decide(k, wide, a, b);
    if known >= 0 { return iconst(I32, known); }
    return gvn_find(base + k, I32, 1, a, b, 0, 0);
}

fn with_const(v: i64, op: i64, c: i64) -> i64 {
    let x .= ins[v];
    return if x.op == op && is_const(x.b) && ins[x.b].imm == c { x.a } else { 0 };
}
// Neighbours of s bits change places: (x & m) << s | (x >> s) & m
fn neighbours(v: i64, s: i64, m: i64) -> i64 {
    let y .= ins[v];
    if y.op != 0x84 { return 0; }
    for i in 2 {
        let x = with_const(with_const(if i == 0 { y.a } else { y.b }, 0x86, s), 0x83, m);
        if x != 0 && with_const(with_const(if i == 0 { y.b } else { y.a }, 0x83, m), 0x88, s) == x { return x; }
    }
    return 0;
}
// The bytes in the other order: a rotated by 32 bits, or a | b as an i32.
fn byte_swapped(wide: bool, a: i64, b: i64) -> i64 {
    if wide { return neighbours(neighbours(a, 16, 0x0000ffff0000ffff), 8, 0x00ff00ff00ff00ff); }
    for i in 2 {
        // Rotations by 24 and 8 of every second byte.
        let l = if i == 0 { a } else { b }; let r = if i == 0 { b } else { a };
        let x = with_const(rotated(l, 24), 0x71, 0x00ff00ff);
        if x != 0 && with_const(rotated(r, 8), 0x71, 0xff00ff00) == x { return x; }
    }
    return 0;
}
fn rotated(v: i64, left: i64) -> i64 { return max(with_const(v, 0x77, left), with_const(v, 0x78, 32 - left)); }
// The bit that a mask of only zeros or only ones comes from, or 0.
fn mask_bit(m: i64) -> i64 {
    let x .= ins[m];
    if (x.op == 0x6b || x.op == 0x7d) && is_const(x.a) && ins[x.a].imm == 0 && ins[x.b].bits <= 1 { return x.b; }
    return 0;
}
inline fn is_load(op: i64) -> bool { return op >= 0x28 && op <= 0x35; }
// What only gives a value: it can't trap and changes nothing.
fn only_value(o: i64) -> bool { return o == SELECT || o == BSWAP || o == LOW || o == HOST || (o >= 0x45 && o <= 0x6c) || (o >= 0x71 && o <= 0x7e) || (o >= 0x83 && o <= 0xa7) || o == 0xac || o == 0xad || (o >= 0xb2 && o <= 0xc4); }
fn is_not(v: i64) -> bool { let x .= ins[v]; return (x.op == 0x73 || x.op == 0x85) && is_const(x.b) && ins[x.b].imm == (if x.op == 0x85 { -1 } else { 0xffffffff }); }
// If a & v can clear the bits of what v flips. An i32 v has zeros above.
fn drops_bits(a: i64, v: i64) -> bool { return is_not(v) && (ins[v].op == 0x85 || ins[a].bits <= 32); }
recursive fn arith(kind: i64, wide: bool, x: i64, y: i64) -> i64 {
    var k = kind; var a = x; var b = y;
    let ty = if wide { I64 } else { I32 };
    let n: i64 = if wide { 64 } else { 32 };
    let base: i64 = if wide { 0x79 } else { 0x67 };
    if is_const(a) && (k <= 2 || is_const(b)) {
        let v, ok = eval(k, wide, ins[a].imm, ins[b].imm);
        if ok { return iconst(ty, v); }
    }
    let commutes = k == 3 || k == 5 || (k >= 10 && k <= 12);
    if commutes && is_const(a) { let t = a; a = b; b = t; }
    if (k == 6 || k == 8) && not_negative(a, n) && not_negative(b, n) { k += 1; }
    let ba: i64 = ins[a].bits; let bb: i64 = ins[b].bits;
    if k > 2 && is_const(b) {
        let v = ins[b].imm;
        let sv = if wide { v } else { sext32(v) };
        let o: i64 = ins[a].op;
        if k == 4 { return arith(3, wide, a, iconst(ty, 0 - v)); }
        if v == 0 {
            if k == 3 || k == 11 || k == 12 { return a; }
            if k == 5 || k == 10 { return b; }
        }
        // Constants move out of sums, up to where they join an address.
        if wide && (k == 5 || k == 13) && o == 0x7c && is_const(ins[a].b) {
            return arith(3, true, arith(k, true, ins[a].a, b), arith(k, true, ins[a].b, b));
        }
        if k == 3 && o == base + 3 && is_const(ins[a].b) { return arith(3, wide, ins[a].a, iconst(ty, ins[ins[a].b].imm + v)); }
        if k == 5 {
            if v == 1 { return a; }
            if v > 0 && (v & (v - 1)) == 0 { return arith(13, wide, a, iconst(ty, ctz(v as! u64))); }
        }
        if k == 7 || k == 9 {
            if v == 1 { return if k == 7 { a } else { iconst(ty, 0) }; }
            if v > 0 && (v & (v - 1)) == 0 {
                return if k == 7 { arith(15, wide, a, iconst(ty, ctz(v as! u64))) } else { arith(10, wide, a, iconst(ty, v - 1)) };
            }
        }
        if k == 10 {
            if v > 0 && (v & (v + 1)) == 0 && ba <= bb { return a; }
            if sv == -1 { return a; }
            if o == base + 10 && is_const(ins[a].b) { return arith(10, wide, ins[a].a, iconst(ty, ins[ins[a].b].imm & v)); }
        }
        if k >= 13 {
            let s = v & (n - 1);
            if s == 0 { return a; }
            if s != v { return arith(k, wide, a, iconst(ty, s)); }
            if k == 14 && ba < n { return arith(15, wide, a, b); }
            if k == 14 && (n - s == 8 || n - s == 16 || s == 32) && with_const(a, base + 13, s) != 0 {
                return convert((if wide { 0xc2 } else { 0xc0 }) + (if s == 32 { 2 } else { (n - s) >> 4 }), ins[a].a);
            }
            if k == 15 && s >= ba { return iconst(ty, 0); }
            if (k == 13 || k == 15) && o == base + k && is_const(ins[a].b) {
                let t = s + ins[ins[a].b].imm;
                return if t >= n { iconst(ty, 0) } else { arith(k, wide, ins[a].a, iconst(ty, t)) };
            }
        }
    }
    if k == 4 {
        // What both sides have goes away.
        var x1 = a; var y1 = b; var c: i64 = 0;
        if ins[a].op == base + 3 && is_const(ins[a].b) { x1 = ins[a].a; c = ins[ins[a].b].imm; }
        if ins[b].op == base + 3 && is_const(ins[b].b) { y1 = ins[b].a; c -= ins[ins[b].b].imm; }
        if x1 == y1 { return iconst(ty, c); }
        if ins[x1].op == base + 3 && ins[x1].b == y1 { return arith(3, wide, ins[x1].a, iconst(ty, c)); }
        if ins[x1].op == base + 3 && ins[x1].a == y1 { return arith(3, wide, ins[x1].b, iconst(ty, c)); }
    }
    if k == 3 && ins[a].op == base + 4 && ins[a].b == b { return ins[a].a; }
    if k == 3 && ins[b].op == base + 4 && ins[b].b == a { return ins[b].a; }
    if k == 10 {
        // x & ((1 << n) - 1)
        for i in 2 {
            let x = if i == 0 { a } else { b }; let m = if i == 0 { b } else { a };
            if ins[m].op != base + 3 || !is_const(ins[m].b) || ins[ins[m].b].imm != (if wide { -1 } else { 0xffffffff }) { continue; }
            let one = ins[ins[m].a];
            if one.op == base + 13 && is_const(one.a) && ins[one.a].imm == 1 && (1 << ins[one.b].bits) <= n { return gvn_find(LOW, ty, ins[x].bits as i64, x, one.b, 0, 0); }
        }
    }
    if k == 11 && ins[a].op == base + 10 && ins[b].op == base + 10 {
        // x & mask | y & ~mask
        for i in 4 {
            let l = if (i & 1) == 0 { ins[a] } else { ins[b] }; let r = if (i & 1) == 0 { ins[b] } else { ins[a] };
            let other: i64 = if i < 2 { r.b } else { r.a };
            if ins[other].op != base + 12 || !is_not(other) { continue; }
            let m: i64 = ins[other].a; let bit = mask_bit(m);
            if bit != 0 && (l.a == m || l.b == m) { return select_of(bit, if l.a == m { l.b } else { l.a }, if i < 2 { r.a } else { r.b }); }
        }
    }
    // Doubling goes last, where it can join an addition.
    if k == 5 && !is_const(b) {
        if ins[a].op == base + 13 && is_const(ins[a].b) { return arith(13, wide, arith(5, wide, ins[a].a, b), ins[a].b); }
        if ins[b].op == base + 13 && is_const(ins[b].b) { return arith(13, wide, arith(5, wide, a, ins[b].a), ins[b].b); }
    }
    if wide && k == 3 && !is_const(b) {
        if ins[a].op == 0x7c && is_const(ins[a].b) { return arith(3, true, arith(3, true, ins[a].a, b), ins[a].b); }
        if ins[b].op == 0x7c && is_const(ins[b].b) { return arith(3, true, arith(3, true, a, ins[b].a), ins[b].b); }
    }
    if (wide && k >= 16 && is_const(b) && ins[b].imm == 32) || (!wide && k == 11) {
        let x = byte_swapped(wide, a, b);
        if x != 0 { return gvn_find(BSWAP, ty, n, x, 0, 0, 0); }
    }
    if k == 11 {
        // The two bytes of x change places: (x & 255) << 8 | x >> 8
        for i in 2 {
            let x = with_const(with_const(if i == 0 { a } else { b }, base + 13, 8), base + 10, 255);
            if x != 0 && ins[x].bits <= 16 && with_const(if i == 0 { b } else { a }, base + 15, 8) == x {
                return arith(15, false, gvn_find(BSWAP, I32, 32, x, 0, 0, 0), iconst(I32, 16));
            }
        }
    }
    if a == b {
        if k == 4 || k == 12 { return iconst(ty, 0); }
        if k == 10 || k == 11 { return a; }
    }
    var bits = n;
    if k <= 2 { bits = 7; }
    else if k == 3 { bits = max(ba, bb) + 1; }
    else if k == 5 { bits = ba + bb; }
    else if k == 7 { bits = ba; }
    else if k == 9 { bits = min(ba, bb); }
    else if k == 10 { bits = min(ba, bb); }
    else if k == 11 || k == 12 { bits = max(ba, bb); }
    else if k == 13 && is_const(b) { bits = ba + ins[b].imm; }
    else if k == 15 { bits = if is_const(b) { ba - ins[b].imm } else { ba }; }
    return gvn_find(base + k, ty, min(bits, n), a, b, 0, 0);
}

fn load_type(op: i64) -> i64, i64, i64 { // type, bytes, bits
    if op == LOAD16 { return V128, 16, 64; }
    if op == 0x28 { return I32, 4, 32; }
    if op == 0x29 { return I64, 8, 64; }
    if op == 0x2a { return F32, 4, 32; }
    if op == 0x2b { return F64, 8, 64; }
    if op == 0x2c { return I32, 1, 32; }
    if op == 0x2d { return I32, 1, 8; }
    if op == 0x2e { return I32, 2, 32; }
    if op == 0x2f { return I32, 2, 16; }
    if op == 0x30 { return I64, 1, 64; }
    if op == 0x31 { return I64, 1, 8; }
    if op == 0x32 { return I64, 2, 64; }
    if op == 0x33 { return I64, 2, 16; }
    if op == 0x34 { return I64, 4, 64; }
    return I64, 4, 32;
}
fn store_bytes(op: i64) -> i64 {
    let n: i64[10] = [4, 8, 4, 8, 1, 2, 1, 2, 4, 16];
    return n[op - 0x36];
}

fn convert(op: i64, a: i64) -> i64 {
    let x .= ins[a];
    let c = x.op == CONST;
    if op == 0xa7 {
        if c { return iconst(I32, x.imm); }
        if x.op == 0xac { return x.a; }
        if x.bits <= 32 && x.op != 0xad { return a; }
        return gvn_find(op, I32, 32, a, 0, 0, 0);
    }
    if op == 0xad { return a; } // an i32 is always zero extended
    if op == 0xac {
        if c { return iconst(I64, sext32(x.imm)); }
        if x.bits <= 31 { return a; }
        return gvn_find(op, I64, 64, a, 0, 0, 0);
    }
    if op >= 0xc0 && op <= 0xc4 {
        let from: i64 = if op == 0xc0 || op == 0xc2 { 8 } else if op == 0xc4 { 32 } else { 16 };
        let ty = if op <= 0xc1 { I32 } else { I64 };
        if c { return iconst(ty, (x.imm << (64 - from)) >> (64 - from)); }
        if x.bits < from { return a; }
        return gvn_find(op, ty, if ty == I32 { 32 } else { 64 }, a, 0, 0, 0);
    }
    if op == 0xbc && c { return iconst(I32, x.imm); }
    if op == 0xbd && c { return iconst(I64, x.imm); }
    if op == 0xbe && c { return iconst(F32, x.imm); }
    if op == 0xbf && c { return iconst(F64, x.imm); }
    var ty = I32;
    if op == 0xa8 || op == 0xa9 || op == 0xaa || op == 0xab || op == 0xbc { ty = I32; }
    else if (op >= 0xae && op <= 0xb1) || op == 0xbd { ty = I64; }
    else if (op >= 0xb2 && op <= 0xb6) || op == 0xbe { ty = F32; }
    else { ty = F64; }
    return gvn_find(op, ty, if ty == I32 { 32 } else { 64 }, a, 0, 0, 0);
}
recursive fn select_of(c: i64, a: i64, b: i64) -> i64 {
    if is_const(c) { return if ins[c].imm != 0 { a } else { b }; }
    if a == b { return a; }
    if ins[a].op == PAIR || ins[b].op == PAIR {
        return pair(select_of(c, ins[a].a, ins[b].a), select_of(c, ins[a].b, ins[b].b));
    }
    return gvn_find(SELECT, ins[a].ty, max(ins[a].bits as i64, ins[b].bits as i64), a, b, c, 0);
}

// Where a v128 is two i64 values, they are only one value here.
fn pair(lo: i64, hi: i64) -> i64 { return mk(PAIR, V128, 64, lo, hi, 0, 0, cur); }
fn not_negative(v: i64, n: i64) -> bool {
    if ins[v].bits < n { return true; }
    let lo, hi = span(v, 3);
    return lo >= 0 && (n == 64 || hi < (1 << 31));
}
