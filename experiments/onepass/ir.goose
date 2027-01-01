// The values of one function. Every value is folded, looked up and placed when
// it is made, so there are no later optimization passes.
import std;
import wasm;

// Numeric operations, loads and stores keep their Wasm opcode.
const PARAM: i64 = 1; const PHI: i64 = 2; const GGET: i64 = 3; const GSET: i64 = 4;
const MEMSIZE: i64 = 5; const MEMGROW: i64 = 6; const CHECK: i64 = 7; /* that a is at most b, or the limit of the memory */ const CALL: i64 = 8;
const CALLI: i64 = 9; const RESULT: i64 = 10; const PAIR: i64 = 12; const FILL: i64 = 13;
const COPY: i64 = 14; const HOST: i64 = 15; // where an address is in this process
const WIDE: i64 = 16; // several steps of the loop behind it, see vector.goose
const SECOND: i64 = 17; // the second result of the instruction before
const BSWAP: i64 = 18;
const LOW: i64 = 19; // the lowest b bits of a
const THREW: i64 = 20; // whether the call before threw an exception
const INIT: i64 = 21; // COPY from data segment number imm
const LANES: i64 = 22; // an instruction for vectors. imm is its code, see lanes.goose
const TGET: i64 = 25; const TSET: i64 = 26; // cell imm + a, if a is below the number in the upper half of imm
const TAIL: i64 = 1; // in the bits of a call that ends its function
const LOAD16: i64 = 0x27; const STORE16: i64 = 0x3f; // of a v128
const SELECT: i64 = 0x1b; const CONST: i64 = 0x41;

const QUIET: i64 = 1; // b of a load that isn't needed without users
const JMP: i64 = 1; const BR: i64 = 2; const SWITCH: i64 = 3; const RET: i64 = 4; const TRAP: i64 = 5; const UNWIND: i64 = 6; // the last two end the function without a result

struct Ins { op: u16, ty: u8, bits: u8, a: u32, b: u32, c: u32, next: u32, bb: u32, imm: i64 }
struct Block {
    first: u32 = 0, last: u32 = 0, phis: u32 = 0, last_phi: u32 = 0,
    term: u8 = 0, cold: bool = false, within: bool = false, cond: u32 = 0, e0: u32 = 0, e1: u32 = 0,
    idom: u32 = 0, far: u32 = 0, depth: u32 = 0, loop_id: u32 = 0, preds: u32 = 0, edges: u32 = 0,
    via: u32 = 0, // edges to take before the last one, see refine.goose
}
struct Via { edge: u32, rest: u32 }
struct Edge { from: u32, to: u32 = 0, idx: u32 = 0, next: u32 = 0, time: u32, args: u32, mask: u32, seq: u32 }
struct Loop {
    header: u32, pre: u32, parent: u32, last: u32 = 0, depth: u32, edges: u32 = 0, tail: u32 = 0,
    pend: u32 = 0, pend_tail: u32 = 0, writes: bool = false, closed: bool = false,
}

var ins: Ins[>..] = [];
var uses: u32[>..] = [];
var blocks: Block[>..] = [];
var edges: Edge[>..] = [];
var vias: Via[>..] = [];
var loops: Loop[>..] = [];
var phi_ops: u32[>..] = [];
var args: u32[>..] = [];
var doms: u32[>..] = [];
var fact_block: u32[>..] = []; // where the truth of a value is known
var fact_true: u8[>..] = [];
var fact_of: u32[>..] = []; // the last fact about its size
var cur: i64 = 0;
var cur_loop: i64 = 0;

const GVN_SIZE: i64 = 4096;
var gvn: u64[GVN_SIZE] = [0; GVN_SIZE];
var gvn_gen: u64 = 0;

fn mk(op: i64, ty: i64, bits: i64, a: i64, b: i64, c: i64, imm: i64, bb: i64) -> i64 {
    let id = ins.len;
    ins.push(Ins { op: op as! u16, ty: ty as! u8, bits: bits as! u8, a: a as! u32, b: b as! u32, c: c as! u32, next: 0, bb: bb as! u32, imm: imm });
    uses.push(0); fact_block.push(0); fact_true.push(0); fact_of.push(0);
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
inline fn is_float(v: i64) -> bool { let t = ins[v].ty; return t >= F32 && t <= V128; }
var twos: i64[>..] = []; // the v128 constants, whose number is where their halves are
fn wide(lo: i64, hi: i64) -> i64 {
    var i: i64 = 0;
    while i < twos.len && (twos[i] != lo || twos[i + 1] != hi) { i += 2; }
    if i == twos.len { twos.push(lo); twos.push(hi); }
    return iconst(V128, i);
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
// Blocks that no path takes any more.
fn gone(b: i64) -> bool { return b > 0 && blocks[b].preds == 0; }
