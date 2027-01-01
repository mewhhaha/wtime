// x86-64-v3 encoder. Instructions go straight into the output window of the
// function's chunk, up to eight bytes at a time.
import std;

const RAX: i64 = 0; const RCX: i64 = 1; const RDX: i64 = 2; const RBX: i64 = 3;
const RSP: i64 = 4; const RBP: i64 = 5; const RSI: i64 = 6; const RDI: i64 = 7;
const R8: i64 = 8; const R9: i64 = 9; const R10: i64 = 10; const R11: i64 = 11;
const R12: i64 = 12; const R13: i64 = 13; const R14: i64 = 14; const R15: i64 = 15;
var ctx: i64 = R15; // where the globals are: R14 if they can be apart from the memory
const NOREG: i64 = -1;

// Shared with the worker processes, so finished code needs no copy.
const OUT_CAP: i64 = 268435456;
var out: u8[OUT_CAP] = [0; OUT_CAP];
var at: i64 = 0;

fn e(v: u64, n: i64) {
    let b = out[at..at + 8];
    var q: u64[1] = [v];
    copy_from(b, bytes_of(q));
    at += n;
}
fn e32(v: i64) { e((v as! u64) & 0xffffffff, 4); }
fn patch32(pos: i64, v: i64) {
    let b = out[pos..pos + 4];
    var q: i32[1] = [v as! i32];
    copy_from(b, bytes_of(q));
}
fn fits8(v: i64) -> bool { return v >= -128 && v <= 127; }
fn fits32(v: i64) -> bool { return v >= -2147483648 && v <= 2147483647; }

// Opcodes: the low byte, plus one of these escapes and an optional prefix in
// bits 16 to 23.
const E0F: i64 = 0x100; const E38: i64 = 0x200; const BYTE: i64 = 0x400;
const P66: i64 = 0x660000; const PF2: i64 = 0xf20000; const PF3: i64 = 0xf30000;

fn head(w: i64, op: i64, reg: i64, x: i64, rm: i64) {
    var v: u64 = 0;
    var n: i64 = 0;
    if op >= 0x10000 { v = (op >> 16) as! u64; n = 8; }
    let rex = 0x40 | (w << 3) | ((reg >> 3) << 2) | ((x >> 3) << 1) | (rm >> 3);
    if rex != 0x40 || (op & BYTE) != 0 { v |= (rex as! u64) << (n as! u64); n += 8; }
    if (op & E0F) != 0 { v |= 0x0f << (n as! u64); n += 8; }
    if (op & E38) != 0 { v |= 0x380f << (n as! u64); n += 16; }
    v |= ((op & 255) as! u64) << (n as! u64);
    e(v, n / 8 + 1);
}
fn rr(w: i64, op: i64, reg: i64, rm: i64) {
    head(w, op, reg, 0, rm);
    e((0xc0 | ((reg & 7) << 3) | (rm & 7)) as! u64, 1);
}

// The memory operand of the next instruction.
var mb: i64 = 0; var mx: i64 = -1; var ms: i64 = 0; var md: i64 = 0;
var mpool: i64 = -1; // an entry of the function's constants instead
var pool: u64[>..] = [];
struct PoolUse { pos: u32, entry: u32, behind: u32 }
var mtail: i64 = 0; // bytes of the instruction after its memory operand
var pool_uses: PoolUse[>..] = [];
fn m_at(base: i64, disp: i64) { mb = base; mx = NOREG; md = disp; }
fn m_idx(base: i64, index: i64, scale: i64, disp: i64) { mb = base; mx = index; ms = scale; md = disp; }

fn m_pool(v: i64) {
    mb = 0; mx = NOREG; md = 0;
    for i in max(pool.len - 24, 0)..pool.len { if pool[i] == v as! u64 { mpool = i; return; } }
    mpool = pool.len;
    pool.push(v as! u64);
}
fn modrm(reg: i64) {
    let r = (reg & 7) << 3;
    if mpool >= 0 {
        e((r | 5) as! u64, 1);
        pool_uses.push(PoolUse { pos: at as! u32, entry: mpool as! u32, behind: mtail as! u32 });
        e(0, 4);
        mpool = -1;
        return;
    }
    var mode = 0x80;
    if md == 0 && (mb & 7) != 5 { mode = 0; } else if fits8(md) { mode = 0x40; }
    if mx != NOREG || (mb & 7) == 4 {
        let x = if mx == NOREG { 4 } else { mx & 7 };
        let sib = (ms << 6) | (x << 3) | (mb & 7);
        if mx == NOREG { e(((mode | r | 4) | ((sib & 0x3f) << 8)) as! u64, 2); }
        else { e(((mode | r | 4) | (sib << 8)) as! u64, 2); }
    } else { e((mode | r | (mb & 7)) as! u64, 1); }
    if mode == 0x40 { e((md as! u64) & 255, 1); } else if mode == 0x80 { e32(md); }
}
fn rm(w: i64, op: i64, reg: i64) {
    head(w, op, reg, if mx == NOREG { 0 } else { mx }, mb);
    modrm(reg);
}

// VEX: map 1 = 0F, 2 = 0F38, 3 = 0F3A. pp 0 = none, 1 = 66, 2 = F3, 3 = F2.
fn vex(map: i64, pp: i64, w: i64, op: i64, reg: i64, v: i64, x: i64, b: i64) {
    let r = (reg >> 3) ^ 1;
    let nv = (v ^ 15) << 3;
    if map == 1 && w == 0 && x < 8 && b < 8 {
        e((0xc5 | (((r << 7) | nv | pp) << 8) | (op << 16)) as! u64, 3);
        return;
    }
    let b1 = (r << 7) | (((x >> 3) ^ 1) << 6) | (((b >> 3) ^ 1) << 5) | map;
    e((0xc4 | (b1 << 8) | (((w << 7) | nv | pp) << 16) | (op << 24)) as! u64, 4);
}
fn vrr(map: i64, pp: i64, w: i64, op: i64, reg: i64, v: i64, b: i64) {
    vex(map, pp, w, op, reg, v, 0, b);
    e((0xc0 | ((reg & 7) << 3) | (b & 7)) as! u64, 1);
}
fn vrm(map: i64, pp: i64, w: i64, op: i64, reg: i64, v: i64) {
    vex(map, pp, w, op, reg, v, if mx == NOREG { 0 } else { mx }, mb);
    modrm(reg);
}

fn mov_rr(w: i64, d: i64, s: i64) { rr(w, 0x8b, d, s); }
fn mov_ri(d: i64, v: i64) {
    if v == 0 { rr(0, 0x31, d, d); }
    else if v > 0 && v <= 0xffffffff { head(0, 0xb8 | (d & 7), 0, 0, d); e32(v); }
    else if fits32(v) { rr(1, 0xc7, 0, d); e32(v); }
    else { head(1, 0xb8 | (d & 7), 0, 0, d); e(v as! u64, 8); }
}
// Keeps the flags.
fn mov_ri_flags(d: i64, v: i64) {
    if v == 0 { head(0, 0xb8 | (d & 7), 0, 0, d); e32(0); } else { mov_ri(d, v); }
}
// alu: 0 add, 1 or, 4 and, 5 sub, 6 xor, 7 cmp.
fn alu_ri(w: i64, k: i64, d: i64, v: i64) {
    if fits8(v) { rr(w, 0x83, k, d); e((v as! u64) & 255, 1); }
    else if d == RAX { head(w, (k << 3) | 5, 0, 0, 0); e32(v); }
    else { rr(w, 0x81, k, d); e32(v); }
}
fn alu_mi(w: i64, k: i64, v: i64) {
    if fits8(v) { rm(w, 0x83, k); e((v as! u64) & 255, 1); }
    else { rm(w, 0x81, k); e32(v); }
}
fn push_r(r: i64) { head(0, 0x50 | (r & 7), 0, 0, r); }
fn pop_r(r: i64) { head(0, 0x58 | (r & 7), 0, 0, r); }
fn syscall() { e(0x050f, 2); }
