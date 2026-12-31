// The values of one function. Every value is folded, looked up and placed when
// it is made, so there are no later optimization passes.
import std;
import wasm;

// Numeric operations, loads and stores keep their Wasm opcode.
const PARAM: i64 = 1; const PHI: i64 = 2; const GGET: i64 = 3; const GSET: i64 = 4;
const MEMSIZE: i64 = 5; const MEMGROW: i64 = 6; const CHECK: i64 = 7; const CALL: i64 = 8;
const CALLI: i64 = 9; const RESULT: i64 = 10; const PAIR: i64 = 12; const FILL: i64 = 13;
const COPY: i64 = 14; const SELECT: i64 = 0x1b; const CONST: i64 = 0x41;

const JMP: i64 = 1; const BR: i64 = 2; const SWITCH: i64 = 3; const RET: i64 = 4; const TRAP: i64 = 5;

// Addresses below 2^SAFE_BITS need no check: they are in memory or fault.
const SAFE_BITS: i64 = 43;
const CHECKED_BITS: i64 = 41;

struct Ins { op: u16, ty: u8, bits: u8, a: u32, b: u32, c: u32, next: u32, bb: u32, imm: i64 }
struct Block {
    first: u32 = 0, last: u32 = 0, phis: u32 = 0, last_phi: u32 = 0,
    term: u8 = 0, cold: bool = false, cond: u32 = 0, e0: u32 = 0, e1: u32 = 0,
    idom: u32 = 0, far: u32 = 0, depth: u32 = 0, loop_id: u32 = 0, preds: u32 = 0, edges: u32 = 0,
}
struct Edge { from: u32, to: u32 = 0, idx: u32 = 0, next: u32 = 0, time: u32, args: u32, mask: u32, seq: u32 }
struct Loop {
    header: u32, pre: u32, parent: u32, last: u32 = 0, depth: u32, edges: u32 = 0, tail: u32 = 0,
    pend: u32 = 0, pend_tail: u32 = 0, writes: bool = false, closed: bool = false,
}

var ins: Ins[>..] = [];
var uses: u32[>..] = [];
var blocks: Block[>..] = [];
var edges: Edge[>..] = [];
var loops: Loop[>..] = [];
var phi_ops: u32[>..] = [];
var args: u32[>..] = [];
var doms: u32[>..] = [];
var fact_block: u32[>..] = []; // where the truth of a value is known
var fact_true: u8[>..] = [];
var check_block: u32[>..] = []; // the block that made sure of an address, plus 1
var cur: i64 = 0;
var cur_loop: i64 = 0;

const GVN_SIZE: i64 = 4096;
var gvn: u64[GVN_SIZE] = [0; GVN_SIZE];
var gvn_gen: u64 = 0;

fn mk(op: i64, ty: i64, bits: i64, a: i64, b: i64, c: i64, imm: i64, bb: i64) -> i64 {
    let id = ins.len;
    ins.push(Ins { op: op as! u16, ty: ty as! u8, bits: bits as! u8, a: a as! u32, b: b as! u32, c: c as! u32, next: 0, bb: bb as! u32, imm: imm });
    uses.push(0); fact_block.push(0); fact_true.push(0); check_block.push(0);
    return id;
}
fn link(id: i64) {
    let b .= blocks[ins[id].bb];
    if b.last == 0 { b.first = id as! u32; } else { ins[b.last].next = id as! u32; }
    b.last = id as! u32;
}
fn use(v: i64) { uses[v] += 1; }
fn effect(op: i64, ty: i64, bits: i64, a: i64, b: i64, c: i64, imm: i64) -> i64 {
    use(a); use(b); use(c);
    let id = mk(op, ty, bits, a, b, c, imm, cur);
    link(id);
    return id;
}
inline fn dominates(b: i64) -> bool { let d = blocks[b].depth; return d <= blocks[cur].depth && doms[d] == b; }

fn new_block(idom: i64) -> i64 {
    let id = blocks.len;
    let depth: i64 = blocks[idom].depth + 1;
    let a: i64 = blocks[idom].far; let b2: i64 = blocks[a].far;
    let far = if blocks[idom].depth + blocks[b2].depth == blocks[a].depth * 2 { b2 } else { idom };
    blocks.push(Block { idom: idom as! u32, far: far as! u32, depth: depth as! u32, loop_id: cur_loop as! u32 });
    // The path from here to the entry, as far as it changed. What was deeper
    // belongs to another path.
    doms.resize(depth + 1, 0xffffffff);
    var b = id; var d = depth;
    while d >= 0 && doms[d] != b {
        doms[d] = b as! u32;
        if d == 0 { break; }
        b = blocks[b].idom; d -= 1;
    }
    cur = id;
    return id;
}

fn width_of(v: i64) -> i64 { return if v < 0 { 64 } else if v == 0 { 0 } else { 64 - clz(v as! u64) }; }
fn iconst(ty: i64, v: i64) -> i64 {
    let value = if ty == I32 || ty == F32 { v & 0xffffffff } else { v };
    return gvn_find(CONST, ty, width_of(value), 0, 0, 0, value);
}
inline fn is_const(v: i64) -> bool { return ins[v].op == CONST; }

// Finds the same value on every path to here, or makes it. A value that does
// not change in a loop goes in front of it.
fn gvn_find(op: i64, ty: i64, bits: i64, a: i64, b: i64, c: i64, imm: i64) -> i64 {
    var h = ((op as! u64) * 0x9e3779b97f4a7c15) ^ ((a as! u64) * 0xc2b2ae3d27d4eb4f) ^ ((b as! u64) * 0x165667b19e3779f9)
        ^ ((c as! u64) * 0x27d4eb2f165667c5) ^ ((imm as! u64) * 0xff51afd7ed558ccd) ^ ((ty as! u64) << 60);
    h ^= h >> 29;
    let slot = ((h * 0x9e3779b97f4a7c15) >> 52) as! i64;
    let g = gvn[slot];
    if (g >> 32) == gvn_gen {
        let id = (g & 0xffffffff) as! i64;
        let x .= ins[id];
        if x.op == op && x.ty == ty && x.a == a && x.b == b && x.c == c && x.imm == imm && (op == CONST || dominates(x.bb)) { return id; }
    }
    var id: i64 = 0;
    if op == CONST { id = mk(op, ty, bits, 0, 0, 0, imm, 0); }
    else {
        var bb = cur;
        // A division may only run where the program runs it.
        let divides = (op >= 0x6d && op <= 0x70) || (op >= 0x7f && op <= 0x82);
        if cur_loop != 0 && !(op >= 0x45 && op <= 0x66) && !(divides && (!is_const(b) || ins[b].imm == 0 || ins[b].imm == -1 || ins[b].imm == 0xffffffff)) {
            let last = max(max(ins[a].bb as i64, ins[b].bb as i64), ins[c].bb as i64);
            var l = cur_loop;
            while l != 0 && last < loops[l].header { bb = loops[l].pre; l = loops[l].parent; }
        }
        use(a); use(b); use(c);
        id = mk(op, ty, bits, a, b, c, imm, bb);
        link(id);
    }
    gvn[slot] = (gvn_gen << 32) | (id as! u64);
    return id;
}

fn sext32(v: i64) -> i64 { return (v << 32) >> 32; }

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
        return gvn_find(base, I32, 1, a, 0, 0, 0);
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
    return gvn_find(base + k, I32, 1, a, b, 0, 0);
}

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
    if (k == 6 || k == 8) && ins[a].bits < n && ins[b].bits < n { k += 1; }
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
            if k == 15 && s >= ba { return iconst(ty, 0); }
            if (k == 13 || k == 15) && o == base + k && is_const(ins[a].b) {
                let t = s + ins[ins[a].b].imm;
                return if t >= n { iconst(ty, 0) } else { arith(k, wide, ins[a].a, iconst(ty, t)) };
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
    let n: i64[9] = [4, 8, 4, 8, 1, 2, 1, 2, 4];
    return n[op - 0x36];
}

fn convert(op: i64, a: i64) -> i64 {
    let x = ins[a];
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

// A v128 is two i64 values. It never exists as one value in the code.
fn pair(lo: i64, hi: i64) -> i64 { return mk(PAIR, V128, 64, lo, hi, 0, 0, cur); }
