// Values with places to machine code. RAX, RCX, XMM14 and XMM15 are free for
// single instructions, R15 is the address of the memory and also its limit.
import std;
import asm;
import wasm;
import ir;
import alloc;
import refine;
import build;
import vector;

const XTMP: i64 = 31; const XTMP2: i64 = 30;
const BASE: i64 = FULL; // of the program's memory
const HOST_BASE: i64 = 1 << 45; // of the runtime's own memory
const USER_BASE: i64 = HOST_BASE + (1 << 42); // of a host module's memory
const MEMORY_SIZE: i64 = -8; // in pages, below the memory
const SHARING: i64 = -16; // not 0 once processes share parts of the memory
const BOUND: i64 = -16; // the same in a library: the limit of the memory
const HOST_SP: i64 = -40; const FLOOR: i64 = -48; const GROWS: i64 = -56; const ARGS: i64 = -112; // see library.goose
var first_global: i64 = -24; // the next below it
const RT: i64 = 0x40000000; // functions of the runtime instead of the module
const RT_GROW: i64 = 0; const RT_COPY: i64 = 1; const RT_FILL: i64 = 2; const RT_TABLE: i64 = 3; const RT_INIT: i64 = 4;
const RT_SEGMENT: i64 = RT + 64; // places of the data segments
const RT_COPY_RAW: i64 = 5; const RT_FILL_RAW: i64 = 6; // of places that are known to be right

// Conditions
const B: i64 = 2; const AE: i64 = 3; const Z: i64 = 4; const NZ: i64 = 5; const BE: i64 = 6; const A: i64 = 7;
const PAR: i64 = 10; const L: i64 = 12; const GE: i64 = 13; const LE: i64 = 14; const G: i64 = 15;

const REL_CAP: i64 = 67108864;
var rel: u32[REL_CAP] = [0; REL_CAP]; // position and function, shared with the workers
var rel_at: i64 = 0;
struct Jump { pos: u32, bb: u32 }
var jumps: Jump[>..] = [];
var ends: u32[>..] = []; // jumps to the end of a branch
var block_at: u32[>..] = [];
var tables: Jump[>..] = []; // jump tables: where the address is needed, and the bb
var order: u32[>..] = [];
var oob: u32[>..] = [];
var thrown: u32[>..] = []; // jumps behind calls, for exceptions that this function doesn't catch
var segment_at: i64[>..] = []; // the addresses of the data segments for memory.init
var frame: i64 = 0; var pushes: i64 = 0;
var position: i64 = 0;
var next_copy: i64 = 1;
var next_reload: i64 = 0;

fn loc_mem(loc: i64) {
    if loc >= OUTGOING { m_at(RSP, (loc - OUTGOING) * 8); }
    else if loc >= INCOMING { m_at(RSP, frame + pushes * 8 + 8 + (loc - INCOMING) * 8); }
    else if loc >= BROAD { m_at(RSP, (out_words + slots.len + (loc - BROAD) * 2) * 8); }
    else { m_at(RSP, (out_words + loc - SLOT) * 8); }
}
fn call_to(target: i64) { jump_to(0xe8, target); }
fn jump_to(op: i64, target: i64) {
    e(op as! u64, 1);
    rel[rel_at] = at as! u32; rel[rel_at + 1] = target as! u32;
    rel_at += 2;
    e(0, 4);
}
fn jcc(c: i64, b: i64) { e((0x800f | (c << 8)) as! u64, 2); jumps.push(Jump { pos: at as! u32, bb: b as! u32 }); e(0, 4); }
fn jmp(b: i64) { e(0xe9, 1); jumps.push(Jump { pos: at as! u32, bb: b as! u32 }); e(0, 4); }
fn short(c: i64) -> i64 { e((if c < 0 { 0xeb } else { 0x70 | c }) as! u64, 2); return at; }
fn land(from: i64) { if at - from > 127 { fail("a short jump is too long"); } out[from - 1] = (at - from) as! u8; fresh_at = -1; zero_at = -1; cmp_at = -1; }

// The next instruction reads one of the function's v128 constants.
fn wide_pool(i: i64) {
    m_pool(twos[i]);
    if mpool + 1 == pool.len { pool.push(twos[i + 1] as! u64); }
    else if pool[mpool + 1] != twos[i + 1] as! u64 { mpool = pool.len; pool.push(twos[i] as! u64); pool.push(twos[i + 1] as! u64); }
}
fn fconst(r: i64, ty: i64, v: i64) {
    if v == 0 { vrr(1, 0, 0, 0x57, r - 16, r - 16, r - 16); return; }
    if ty == V128 {
        if (twos[v] & twos[v + 1]) == -1 { vrr(1, 1, 0, 0x76, r - 16, r - 16, r - 16); return; }
        wide_pool(v); vrm(1, 0, 0, 0x10, r - 16, 0);
        return;
    }
    m_pool(v);
    vrm(1, if ty == F32 { 2 } else { 3 }, 0, 0x10, r - 16, 0);
}
var keep_flags = false;
fn const_to(r: i64, v: i64) { if r >= 16 { fconst(r, ins[v].ty, ins[v].imm); } else if keep_flags { mov_ri_flags(r, ins[v].imm); } else { mov_ri(r, ins[v].imm); } }
fn move_reg(d: i64, s: i64) {
    if d == s { return; }
    if d >= 16 && s >= 16 { vrr(1, 0, 0, 0x28, d - 16, 0, s - 16); }
    else if d >= 16 { vrr(1, 1, 1, 0x6e, d - 16, 0, s); }
    else if s >= 16 { vrr(1, 1, 1, 0x7e, s - 16, 0, d); }
    else { mov_rr(1, d, s); }
}
// The instruction before this one put a register into a slot.
var fresh_at: i64 = 0; var fresh_loc: i64 = 0; var fresh_reg: i64 = 0;
fn load_loc(r: i64, loc: i64) {
    if loc < 32 { move_reg(r, loc); return; }
    if fresh_at == at && fresh_loc == loc { move_reg(r, fresh_reg); return; }
    loc_mem(loc);
    if r >= 16 { vrm(1, if is_broad(loc) { 0 } else { 3 }, 0, 0x10, r - 16, 0); } else { rm(1, 0x8b, r); }
}
fn store_loc(loc: i64, r: i64) {
    if loc < 32 { move_reg(loc, r); return; }
    loc_mem(loc);
    if r >= 16 { vrm(1, if is_broad(loc) { 0 } else { 3 }, 0, 0x11, r - 16, 0); } else { rm(1, 0x89, r); }
    fresh_at = at; fresh_loc = loc; fresh_reg = r;
}
// Where a value is for the instruction that is being written.
var now: i64 = 0;
fn where(v: i64) -> i64 {
    if early && ins[v].op == PARAM { return param_loc[ins[v].imm]; }
    let h: i64 = home[v];
    if h < 32 && now <= until[v] { return h; }
    let c: i64 = copy_of[v];
    if c != 0 && copies[c].at <= now && now <= copies[c].until { return copies[c].reg; }
    return if saved[v] != 0 { SLOT - 1 + saved[v] } else { AGAIN };
}
fn is_reg(v: i64) -> bool { let h = where(v); return h >= 0 && h < 32; }
// A register with the value, its own or the given one.
recursive fn reg_of(v: i64, scratch: i64) -> i64 {
    if is_const(v) { const_to(scratch, v); return scratch; }
    let h: i64 = where(v);
    if h >= 0 && h < 32 { return h; }
    if h == AGAIN { let b = reg_of(ins[v].a, scratch); m_at(b, ins[ins[v].b].imm); rm(1, 0x8d, scratch); return scratch; }
    if h < 0 { fail("a value has no place", v); }
    load_loc(scratch, h);
    return scratch;
}
fn into(r: i64, v: i64) { let s = reg_of(v, r); move_reg(r, s); }
fn target(v: i64) -> i64 { return if is_reg(v) { where(v) } else if is_float(v) { XTMP } else { RAX }; }
fn done(v: i64, r: i64) {
    let h: i64 = where(v);
    if h < 0 { return; }
    if h != r { store_loc(h, r); }
    if saved[v] != 0 && h < 32 { store_loc(SLOT + saved[v] - 1, h); }
}

var checked_at: i64 = 0; var checked: i64 = 0; // what the check before this instruction left in RAX
fn guest(address: i64, offset: i64, scratch: i64) {
    if is_const(address) {
        let v = ins[address].imm + offset;
        if fits32(v) { m_at(R15, v); } else { mov_ri(scratch, v); m_idx(R15, scratch, 0, 0); }
        return;
    }
    if checked_at == at && checked == address { m_idx(R15, RAX, 0, offset); return; }
    if where(address) == AGAIN {
        let more = ins[ins[address].b].imm + offset;
        if fits32(more) { m_idx(R15, reg_of(ins[address].a, scratch), 0, more); return; }
    }
    m_idx(R15, reg_of(address, scratch), 0, offset);
}
// The memory operand of a load or store.
fn operand(v: i64, scratch: i64) {
    let x .= ins[v];
    let offset = sext32(x.imm); let scale = x.imm >> 40;
    if x.c == 0 { guest(x.a, offset, scratch); return; }
    if x.a == 0 { m_idx(R15, reg_of(x.c, scratch), scale, offset); return; }
    let i = reg_of(x.c, scratch);
    if is_reg(x.a) { m_idx(where(x.a), i, scale, offset); return; }
    if i != scratch { let b = reg_of(x.a, scratch); m_idx(b, i, scale, offset); return; }
    if scale > 0 { rr(1, 0xc1, 4, scratch); e(scale as! u64, 1); }
    if where(x.a) == AGAIN {
        let y .= ins[x.a];
        if is_reg(y.a) { rr(1, 0x03, scratch, where(y.a)); } else { loc_mem(where(y.a)); rm(1, 0x03, scratch); }
        alu_ri(1, 0, scratch, ins[y.b].imm);
    } else { loc_mem(where(x.a)); rm(1, 0x03, scratch); }
    m_at(scratch, offset);
}
// The register that reading the value needs, besides its own scratch.
fn reads(v: i64, r: i64) -> bool {
    if is_const(v) { return false; }
    if where(v) == FOLDED { return where(ins[v].a) == r || where(ins[v].c) == r; }
    if where(v) == AGAIN { return where(ins[v].a) == r; }
    return where(v) == r;
}
// op r, v for any place v is in. The opcode reads r/m.
fn op_rv(w: i64, op: i64, r: i64, v: i64) {
    if is_const(v) { const_to(RCX, v); rr(w, op, r, RCX); return; }
    let h: i64 = where(v);
    if h == FOLDED { operand(v, RCX); rm(w, op, r); }
    else if h == AGAIN { rr(w, op, r, reg_of(v, RCX)); }
    else if h < 32 { rr(w, op, r, h); }
    else { loc_mem(h); rm(w, op, r); }
}
fn alu_rv(w: i64, k: i64, r: i64, v: i64) {
    if is_const(v) {
        let c = if w == 1 { ins[v].imm } else { sext32(ins[v].imm) };
        if fits32(c) { alu_ri(w, k, r, c); return; }
        m_pool(c); rm(1, (k << 3) | 3, r);
        return;
    }
    op_rv(w, (k << 3) | 3, r, v);
}
fn vex_rv(pp: i64, op: i64, d: i64, a: i64, v: i64) {
    if is_const(v) {
        if ins[v].imm == 0 { fconst(XTMP2, F64, 0); vrr(1, pp, 0, op, d - 16, a - 16, XTMP2 - 16); }
        else { m_pool(ins[v].imm); vrm(1, pp, 0, op, d - 16, a - 16); }
    }
    else if where(v) < 32 { vrr(1, pp, 0, op, d - 16, a - 16, where(v) - 16); }
    else { loc_mem(where(v)); vrm(1, pp, 0, op, d - 16, a - 16); }
}

struct Move { to: u32, from: i32, value: u32, done: bool, more: i32 = 0 }
var moves: Move[>..] = [];
// A value with a slot is always there as well.
fn is_at(v: i64, loc: i64) -> bool { return where(v) == loc || (saved[v] != 0 && SLOT - 1 + saved[v] == loc); }
fn add_move(to: i64, v: i64) {
    if is_const(v) { moves.push(Move { to: to as! u32, from: -1, value: v as! u32, done: false }); return; }
    if is_at(v, to) { return; }
    if where(v) == AGAIN {
        moves.push(Move { to: to as! u32, from: where(ins[v].a) as! i32, value: v as! u32, done: false, more: ins[ins[v].b].imm as! i32 });
        return;
    }
    if where(v) < 0 { fail("a moved value has no place", v); }
    moves.push(Move { to: to as! u32, from: where(v) as! i32, value: v as! u32, done: false });
}
fn move_one(to: i64, from: i64, more: i64) {
    if more != 0 {
        let r = if to < 16 { to } else { RAX };
        if from < 16 { m_at(from, more); } else { load_loc(r, from); m_at(r, more); }
        rm(1, 0x8d, r);
        if r != to { store_loc(to, r); }
        return;
    }
    if to >= 32 && from >= 32 { let r = if is_broad(to) { XTMP2 } else { RAX }; load_loc(r, from); store_loc(to, r); }
    else if to >= 32 { store_loc(to, from); }
    else { load_loc(to, from); }
}
// All at once: a place that is still read is written last, and a circle goes
// through a free register.
fn do_moves() {
    var left = moves.len;
    while left > 0 {
        var moved = false;
        for i in moves.len {
            let m = moves[i];
            if m.done || m.from < 0 { continue; }
            var blocked = false;
            for o, j in moves { if j != i && !o.done && o.from == (m.to as! i32) { blocked = true; break; } }
            if blocked { continue; }
            move_one(m.to, m.from, m.more);
            moves[i].done = true; left -= 1; moved = true;
        }
        if moved { continue; }
        // Only circles and constants are left.
        var any: i64 = -1;
        for m, i in moves { if !m.done && m.from >= 0 { any = i; break; } }
        if any < 0 { break; }
        let from = moves[any].from;
        let tmp: i64 = if from >= 32 { XTMP } else if from >= 16 { XTMP } else { RCX };
        load_loc(tmp, from);
        for &m in moves { if !m.done && m.from == from { m.from = tmp as! i32; } }
    }
    for m in moves {
        if m.done || m.from >= 0 { continue; }
        if m.to < 32 { const_to(m.to, m.value); }
        else if is_broad(m.to) { const_to(XTMP, m.value); store_loc(m.to, XTMP); }
        else {
            let c = ins[m.value].imm;
            if fits32(c) { loc_mem(m.to); rm(1, 0xc7, 0); e32(c); } else { mov_ri(RAX, c); store_loc(m.to, RAX); }
        }
    }
    moves.clear();
}

fn path_has_moves(via: i64, id: i64) -> bool {
    var x = vias[via];
    while x.edge != 0 { if edge_has_moves(x.edge) { return true; } x = vias[x.rest]; }
    return edge_has_moves(id);
}
fn path_moves(via: i64) {
    var x = vias[via];
    while x.edge != 0 { edge_moves(x.edge); x = vias[x.rest]; }
}
fn edge_has_moves(id: i64) -> bool {
    let to: i64 = edges[id].to;
    var phi: i64 = blocks[to].phis;
    while phi != 0 {
        if uses[phi] > 0 {
            let x: i64 = phi_ops[ins[phi].imm + edges[id].idx];
            if is_const(x) || !is_at(x, home[phi]) || (saved[phi] != 0 && home[phi] < 32 && !is_at(x, SLOT - 1 + saved[phi])) { return true; }
        }
        phi = ins[phi].next;
    }
    return false;
}
fn edge_moves(id: i64) {
    let to: i64 = edges[id].to;
    var phi: i64 = blocks[to].phis;
    while phi != 0 {
        if uses[phi] > 0 { add_move(home[phi], phi_ops[ins[phi].imm + edges[id].idx]); }
        phi = ins[phi].next;
    }
    do_moves();
    phi = blocks[to].phis;
    while phi != 0 {
        // Its own slot still has it.
        if uses[phi] > 0 && saved[phi] != 0 && home[phi] < 32 && !is_at(phi_ops[ins[phi].imm + edges[id].idx], SLOT - 1 + saved[phi]) { store_loc(SLOT + saved[phi] - 1, home[phi]); }
        phi = ins[phi].next;
    }
}

// The instruction before this one set the flags by this register.
var zero_at: i64 = 0; var zero_reg: i64 = 0;
fn test(w: i64, r: i64) { if zero_at != at || zero_reg != r { rr(w, 0x85, r, r); } }
fn int_cond(k: i64) -> i64 {
    let cc: i64[11] = [Z, Z, NZ, L, B, G, A, LE, BE, GE, AE];
    return cc[k];
}
// Sets the flags for x & y.
fn test_and(v: i64) -> i64 {
    let x = reg_of(ins[v].a, RAX); let y: i64 = ins[v].b;
    if is_const(y) && ins[y].imm >= 0 && ins[y].imm < 128 { rr(0, 0xf6 | BYTE, 0, x); e(ins[y].imm as! u64, 1); }
    else if is_const(y) && ins[y].imm >= 0 && ins[y].imm <= 0xffffffff { rr(0, 0xf7, 0, x); e(ins[y].imm as! u64, 4); }
    else { op_rv(if ins[v].op == 0x83 { 1 } else { 0 }, 0x85, x, y); }
    return NZ;
}
fn land_ends(from: i64, to: i64) {
    for i in from..to { let x: i64 = ends[i]; patch32(x - 4, at - x); }
    for i in to..ends.len { ends[from + i - to] = ends[i]; }
    ends.resize(ends.len - (to - from), 0);
    zero_at = -1; fresh_at = -1; cmp_at = -1;
}
// Jumps to a block if c is as it says, and to the end of a branch for block 0.
recursive fn jump_if(c: i64, truth: bool, to: i64) {
    if where(c) != FOLDED || !splits(c) {
        let o: i64 = ins[c].op;
        if where(c) == FOLDED && (o == 0x5b || o == 0x5c || o == 0x61 || o == 0x62) { jump_equal(c, (o == 0x5b || o == 0x61) == truth, to); return; }
        let k = flags(c);
        let same = cmp_at == at;
        jcc(if truth { k } else { k ^ 1 }, to);
        if same { cmp_at = at; }
        if to == 0 { jumps.pop(); ends.push(at as! u32); }
        return;
    }
    if (ins[c].op == 0x72) == truth { jump_if(ins[c].a, truth, to); jump_if(ins[c].b, truth, to); return; }
    // The first part can decide that there is no jump.
    let n = ends.len;
    jump_if(ins[c].a, !truth, 0);
    let m = ends.len;
    jump_if(ins[c].b, truth, to);
    land_ends(n, m);
}
fn jump_out(k: i64, to: i64) { jcc(k, to); if to == 0 { jumps.pop(); ends.push(at as! u32); } }
// Floats are also not equal where one of them is no number.
fn jump_equal(c: i64, equal: bool, to: i64) {
    let x = reg_of(ins[c].a, XTMP); let y = ins[c].b;
    if is_const(y) { let z = reg_of(y, XTMP2); vrr(1, if ins[c].op >= 0x61 { 1 } else { 0 }, 0, 0x2e, x - 16, 0, z - 16); }
    else { vex_rv(if ins[c].op >= 0x61 { 1 } else { 0 }, 0x2e, x, 16, y); }
    if !equal { jump_out(NZ, to); jump_out(PAR, to); return; }
    let n = ends.len;
    jump_out(PAR, 0);
    jump_out(Z, to);
    land_ends(n, n + 1);
}
// Sets the flags and returns the condition that holds when the value is true.
fn flags(c: i64) -> i64 {
    let op: i64 = ins[c].op;
    if op == THREW { return B; }
    if where(c) == FOLDED && is_and(op) { return test_and(c); }
    if where(c) != FOLDED && !is_const(c) || !is_compare(op) {
        if in_slot(c) { loc_mem(where(c)); alu_mi(1, 7, 0); } else { test(1, reg_of(c, RAX)); }
        return NZ;
    }
    return compare_flags(c);
}
// The instruction before this one, or before the jump here, compared these.
var cmp_at: i64 = 0; var cmp_a: i64 = 0; var cmp_b: i64 = 0; var cmp_w: i64 = 0;
fn in_slot(v: i64) -> bool { let h = where(v); return h >= 32 && !(fresh_at == at && fresh_loc == h); }
fn compare_flags(v: i64) -> i64 {
    let op: i64 = ins[v].op; let a: i64 = ins[v].a; let b: i64 = ins[v].b;
    if op >= 0x5b {
        let double = op >= 0x61;
        let k = op - (if double { 0x61 } else { 0x5b });
        let pp: i64 = if double { 1 } else { 0 };
        if k <= 1 {
            let x = reg_of(a, XTMP);
            mtail = 1;
            vex_rv(if double { 3 } else { 2 }, 0xc2, XTMP, x, b);
            mtail = 0;
            e(if k == 0 { 0 } else { 4 }, 1);
            vrr(1, 1, 0, 0x7e, XTMP - 16, 0, RAX);
            rr(0, 0x85, RAX, RAX);
            return NZ;
        }
        // lt gt le ge: "above" is false for NaN.
        let swap = k == 2 || k == 4;
        let x = reg_of(if swap { b } else { a }, XTMP);
        let y = if swap { a } else { b };
        if is_const(y) { let z = reg_of(y, XTMP2); vrr(1, pp, 0, 0x2e, x - 16, 0, z - 16); }
        else if where(y) < 32 { vrr(1, pp, 0, 0x2e, x - 16, 0, where(y) - 16); }
        else { loc_mem(where(y)); vrm(1, pp, 0, 0x2e, x - 16, 0); }
        return if k <= 3 { A } else { AE };
    }
    let wide = op >= 0x50;
    let w: i64 = if wide { 1 } else { 0 };
    let k = op - (if wide { 0x50 } else { 0x45 });
    if where(a) == FOLDED && ins[a].op >= 0x71 { let _ = test_and(a); return int_cond(k); }
    if where(a) == FOLDED {
        let l: i64 = ins[a].op;
        operand(a, RCX);
        let v = if b == 0 { 0 } else if wide { ins[b].imm } else { sext32(ins[b].imm) };
        if l == 0x2d || l == 0x31 { rm(0, 0x80, 7); e(v as! u64, 1); } else { alu_mi(w, 7, v); }
        return int_cond(k);
    }
    if cmp_at == at && cmp_a == a && cmp_b == b && cmp_w == w { return int_cond(k); }
    let c = if b == 0 { 0 } else if wide { ins[b].imm } else { sext32(ins[b].imm) };
    let fixed = b == 0 || (is_const(b) && fits32(c));
    if !is_const(a) && in_slot(a) && (fixed || (!is_const(b) && is_reg(b))) {
        loc_mem(where(a));
        if fixed { alu_mi(w, 7, c); } else { rm(w, 0x39, where(b)); }
    } else {
        let x = reg_of(a, RAX);
        if fixed && c == 0 { if k <= 2 { test(w, x); } else { rr(w, 0x85, x, x); } } else { alu_rv(w, 7, x, b); }
    }
    cmp_at = at; cmp_a = a; cmp_b = b; cmp_w = w;
    return int_cond(k);
}

fn emit_compare(v: i64) {
    let c = compare_flags(v);
    let d = target(v);
    head(0, 0x90 | c | E0F | BYTE, 0, 0, RAX); e(0xc0, 1);
    rr(0, 0xb6 | E0F, d, RAX);
    done(v, d);
}
fn emit_select(v: i64) {
    let a: i64 = ins[v].a; let b: i64 = ins[v].b;
    let c = flags(ins[v].c);
    keep_flags = true;
    if is_float(v) {
        let d = target(v);
        // Keep d free of a until the jump.
        into(XTMP, b);
        let over = short(c ^ 1);
        into(XTMP, a);
        land(over);
        move_reg(d, XTMP);
        done(v, d);
        keep_flags = false;
        return;
    }
    let d = target(v);
    if d != RAX && where(a) != d && !is_const(a) {
        into(d, b);
        if where(a) < 32 { rr(1, 0x40 | c | E0F, d, where(a)); } else { loc_mem(where(a)); rm(1, 0x40 | c | E0F, d); }
        keep_flags = false; done(v, d); return;
    }
    if d != RAX && where(b) != d && !is_const(b) {
        into(d, a);
        if where(b) < 32 { rr(1, 0x40 | (c ^ 1) | E0F, d, where(b)); } else { loc_mem(where(b)); rm(1, 0x40 | (c ^ 1) | E0F, d); }
        keep_flags = false; done(v, d); return;
    }
    into(RAX, b);
    if is_const(a) { const_to(RCX, a); rr(1, 0x40 | c | E0F, RAX, RCX); }
    else if where(a) < 32 { rr(1, 0x40 | c | E0F, RAX, where(a)); }
    else { loc_mem(where(a)); rm(1, 0x40 | c | E0F, RAX); }
    keep_flags = false;
    done(v, RAX);
}

// The high half of the product with the constant 2^64 * (2^l - d) / d.
fn reciprocal(d: i64) -> u64, i64 {
    let l = 64 - clz((d - 1) as! u64);
    let y = d as! u64;
    var r: u64 = if l == 64 { 0 - y } else { ((1 as u64) << (l as! u64)) - y };
    var q: u64 = 0;
    for _ in 64 {
        let top = r >> 63;
        r = r << 1;
        q = q << 1;
        if top != 0 || r >= y { r -= y; q |= 1; }
    }
    return q + 1, l;
}
fn emit_divide(v: i64, k: i64, w: i64) {
    let a: i64 = ins[v].a; let b: i64 = ins[v].b;
    let rest = k >= 8;
    let d = target(v);
    if (k == 7 || k == 9) && is_const(b) && ins[b].imm != 0 {
        // RAX = quotient, the dividend stays readable.
        let y = ins[b].imm;
        var x = reg_of(a, RCX);
        if x == RDX { mov_rr(1, RCX, RDX); x = RCX; }
        if ins[a].bits <= 32 {
            var q = 0xffffffffffffffff / (y as! u64) + 1;
            mov_ri(RAX, q as! i64);
            rr(1, 0xf7, 4, x);
            mov_rr(1, RAX, RDX);
        } else {
            let m, l = reciprocal(y);
            mov_ri(RAX, m as! i64);
            rr(1, 0xf7, 4, x);
            // ((x - high) / 2 + high) >> (l - 1). RCX may hold x.
            mov_rr(1, RAX, x);
            rr(1, 0x2b, RAX, RDX);
            rr(1, 0xd1, 5, RAX);
            rr(1, 0x03, RAX, RDX);
            if l > 1 { rr(1, 0xc1, 5, RAX); e((l - 1) as! u64, 1); }
        }
        if rest {
            // x - quotient * y
            if fits32(y) { rr(1, 0x69, RAX, RAX); e32(y); } else { mov_ri(RDX, y); rr(1, 0xaf | E0F, RAX, RDX); }
            mov_rr(1, RDX, x);
            rr(1, 0x2b, RDX, RAX);
            move_reg(d, RDX);
        } else { move_reg(d, RAX); }
        done(v, d);
        return;
    }
    let y = if is_reg(b) && where(b) != RDX { where(b) as i64 } else { into(RCX, b); RCX };
    into(RAX, a);
    var over: i64 = 0;
    if k == 8 {
        rr(w, 0x83, 7, y); e(255, 1);
        let go = short(NZ);
        rr(0, 0x31, RDX, RDX);
        over = short(-1);
        land(go);
    }
    if k == 7 || k == 9 { rr(0, 0x31, RDX, RDX); rr(w, 0xf7, 6, y); }
    else { head(w, 0x99, 0, 0, 0); rr(w, 0xf7, 7, y); }
    if over != 0 { land(over); }
    move_reg(d, if rest { RDX } else { RAX });
    done(v, d);
}

fn set_carry(v: i64) {
    let x .= ins[v]; let o: i64 = x.op;
    if o == 0x88 || o == 0x76 { let r = reg_of(x.a, RAX); rr(if o == 0x88 { 1 } else { 0 }, 0xba | E0F, 4, r); e(if o == 0x88 { 63 } else { 31 }, 1); return; }
    let above = o == 0x4b || o == 0x56;
    let a: i64 = if above { x.b } else { x.a }; let b: i64 = if above { x.a } else { x.b };
    let r = reg_of(a, RAX);
    alu_rv(if o >= 0x50 { 1 } else { 0 }, 7, r, b);
}
fn emit_int(v: i64, op: i64) {
    let wide = op >= 0x79;
    let w: i64 = if wide { 1 } else { 0 };
    let k = op - (if wide { 0x79 } else { 0x67 });
    let a: i64 = ins[v].a; let b: i64 = ins[v].b;
    let d = target(v);
    if k <= 2 {
        let code: i64[3] = [0xbd, 0xbc, 0xb8];
        op_rv(w, code[k] | E0F | PF3, d, a);
        done(v, d);
        return;
    }
    if k >= 6 && k <= 9 { emit_divide(v, k, w); return; }
    if k <= 4 && where(b) == FOLDED && !is_load(ins[b].op) && ins[b].op != 0x86 && ins[b].op != 0x74 {
        set_carry(b);
        keep_flags = true; into(d, a); keep_flags = false;
        alu_ri(w, if k == 3 { 2 } else { 3 }, d, 0);
        done(v, d);
        return;
    }
    if k == 10 && where(b) == FOLDED && !is_load(ins[b].op) {
        let y = reg_of(ins[b].a, RCX); let x = reg_of(a, RAX);
        vrr(2, 0, w, 0xf2, d, y, x);
        done(v, d);
        return;
    }
    if k == 3 {
        if ins[v].c != 0 {
            let inner = is_const(ins[a].b);
            var q: i64 = if inner { b } else { ins[a].b };
            let c: i64 = if inner { ins[a].b } else { b };
            var s: i64 = 0;
            if where(q) == FOLDED { s = ins[ins[q].b].imm; q = ins[q].a; }
            let y = reg_of(q, RCX); let x = reg_of(ins[a].a, RAX);
            m_idx(x, y, s, ins[c].imm); rm(1, 0x8d, d);
            done(v, d);
            return;
        }
        if where(b) == FOLDED && ins[b].op == (if wide { 0x86 } else { 0x74 }) {
            let s = ins[ins[b].b].imm;
            let y = reg_of(ins[b].a, RCX);
            let x = reg_of(a, RAX);
            m_idx(x, y, s, 0);
            rm(w, 0x8d, d);
            done(v, d);
            return;
        }
        if is_reg(a) && where(a) != d {
            if is_const(b) {
                let c = if wide { ins[b].imm } else { sext32(ins[b].imm) };
                if fits32(c) { m_at(where(a), c); rm(w, 0x8d, d); done(v, d); return; }
            } else if is_reg(b) && where(b) != d { m_idx(where(a), where(b), 0, 0); rm(w, 0x8d, d); done(v, d); return; }
        }
    }
    if k >= 13 {
        if is_const(b) {
            let s = ins[b].imm;
            if k >= 16 {
                let x = reg_of(a, RAX);
                vrr(3, 3, w, 0xf0, d, 0, x);
                e((if k == 16 { (if wide { 64 } else { 32 }) - s } else { s }) as! u64, 1);
            } else if where(a) == FOLDED { into(d, ins[a].a); rr(0, 0xc1 | P66, 0, d); e(8, 1);
            } else {
                into(d, a);
                let sub: i64 = if k == 13 { 4 } else if k == 14 { 7 } else { 5 };
                rr(w, 0xc1, sub, d); e(s as! u64, 1);
            }
        } else if k >= 16 {
            into(RCX, b); into(RAX, a);
            rr(w, 0xd3, k - 16, RAX);
            move_reg(d, RAX);
        } else {
            let s = reg_of(b, RCX);
            let x = reg_of(a, RAX);
            vrr(2, if k == 13 { 1 } else if k == 14 { 2 } else { 3 }, w, 0xf7, d, s, x);
        }
        done(v, d);
        return;
    }
    let alu: i64 = if k == 3 { 0 } else if k == 4 { 5 } else if k == 10 { 4 } else if k == 11 { 1 } else { 6 };
    if k == 5 && is_const(b) && fits32(if wide { ins[b].imm } else { sext32(ins[b].imm) }) {
        let c = if wide { ins[b].imm } else { sext32(ins[b].imm) };
        let x = reg_of(a, RAX);
        if fits8(c) { rr(w, 0x6b, d, x); e((c as! u64) & 255, 1); } else { rr(w, 0x69, d, x); e32(c); }
        done(v, d);
        return;
    }
    if k == 10 && wide && is_const(b) && ins[b].imm >= 0 && fits32(ins[b].imm) {
        // The upper half becomes zero either way.
        into(d, a); alu_ri(0, 4, d, ins[b].imm); done(v, d); return;
    }
    if k == 10 && wide && is_const(b) && ins[b].imm == 0xffffffff { let x = reg_of(a, RAX); mov_rr(0, d, x); done(v, d); return; }
    if k == 10 && !wide && is_const(b) && ins[b].imm == 255 { let x = reg_of(a, RAX); rr(0, 0xb6 | E0F | BYTE, d, x); done(v, d); return; }
    var r = d; var y = b;
    if k != 4 && !is_const(b) && is_reg(a) && where(a) != d && !is_reg(b) {
        // Loading into the result saves a move.
        y = a;
        if where(b) == FOLDED { operand(b, RCX); rm(w, 0x8b, d); } else { into(d, b); }
    } else if k == 4 && where(b) == d && where(a) != d && !is_const(a) && d != RAX {
        rr(w, 0xf7, 3, d); op_rv(w, 3, d, a); done(v, d); return;
    } else if reads(b, d) && !(where(b) == d && where(a) == d) {
        if k != 4 && where(b) == d { y = a; } else { r = RAX; into(RAX, a); }
    } else if k != 4 && is_reg(a) && is_reg(b) && where(a) != d && start[a] > start[b] {
        // The move is for the value that was there first, the other one may be late.
        y = a; into(d, b);
    } else { into(d, a); }
    if k == 5 { op_rv(w, 0xaf | E0F, r, y); } else { alu_rv(w, alu, r, y); if r == d { zero_at = at; zero_reg = d; } }
    move_reg(d, r);
    done(v, d);
}

fn emit_load(v: i64, op: i64) {
    operand(v, RCX);
    if uses[v] == 0 && op != LOAD16 { // only faults, but on any of its bytes
        let _, n, _ = load_type(op);
        rm(n / 8, if n == 1 { 0x38 | BYTE } else if n == 2 { 0x39 | P66 } else { 0x39 }, RAX);
        return;
    }
    let d = target(v);
    if op == LOAD16 { vrm(1, 0, 0, 0x10, d - 16, 0); }
    else if op == 0x2a { vrm(1, 2, 0, 0x10, d - 16, 0); }
    else if op == 0x2b { vrm(1, 3, 0, 0x10, d - 16, 0); }
    else {
        let code: i64[14] = [0x8b, 0x8b, 0, 0, 0x1be, 0x1b6, 0x1bf, 0x1b7, 0x1be, 0x1b6, 0x1bf, 0x1b7, 0x63, 0x8b];
        rm(if op == 0x29 || op == 0x30 || op == 0x32 || op == 0x34 { 1 } else { 0 }, code[op - 0x28], d);
    }
    done(v, d);
}
fn emit_store(v: i64, op: i64) {
    let x: i64 = ins[v].b;
    let n = store_bytes(op);
    if n == 16 { let r = reg_of(x, XTMP); operand(v, RCX); vrm(1, 0, 0, 0x11, r - 16, 0); return; }
    if is_const(x) {
        let c = if n == 8 { ins[x].imm } else { sext32(ins[x].imm) };
        if fits32(c) {
            operand(v, RCX);
            if n == 1 { rm(0, 0xc6, 0); e((c as! u64) & 255, 1); }
            else if n == 2 { rm(0, 0xc7 | P66, 0); e((c as! u64) & 65535, 2); }
            else { rm(if n == 8 { 1 } else { 0 }, 0xc7, 0); e32(c); }
            return;
        }
        mov_ri(RAX, c);
        operand(v, RCX);
        rm(1, 0x89, RAX);
        return;
    }
    if home[x] == FOLDED {
        let o: i64 = ins[x].b; let w: i64 = if n == 8 { 1 } else { 0 };
        let k = ins[x].op as i64 - (if n == 8 { 0x79 } else { 0x67 });
        let alu: i64 = if k == 3 { 0 } else if k == 4 { 5 } else if k == 10 { 4 } else if k == 11 { 1 } else { 6 };
        let c = if n == 8 { ins[o].imm } else { sext32(ins[o].imm) };
        if is_const(o) && fits32(c) { operand(v, RCX); alu_mi(w, alu, c); return; }
        let r = reg_of(o, RAX);
        operand(v, RCX); rm(w, (alu << 3) | 1, r);
        return;
    }
    let r = reg_of(x, if is_float(x) { XTMP } else { RAX });
    operand(v, RCX);
    if r >= 16 { vrm(1, if n == 4 { 2 } else { 3 }, 0, 0x11, r - 16, 0); }
    else if n == 1 { rm(0, 0x88 | BYTE, r); }
    else if n == 2 { rm(0, 0x89 | P66, r); }
    else { rm(if n == 8 { 1 } else { 0 }, 0x89, r); }
}
fn lea_at(r: i64) -> i64 { head(1, 0x8d, r, 0, 0); e((((r & 7) << 3) | 5) as! u64, 1); e(0, 4); return at; }
fn emit_block_move(v: i64, op: i64) {
    let d: i64 = ins[v].a; let s: i64 = ins[v].b; let n: i64 = ins[v].c;
    if op != INIT && is_const(n) && ins[n].imm > 0 && ins[n].imm <= 64 && (op == COPY || is_const(s)) {
        let size = ins[n].imm;
        // Two registers that may overlap cover every size. All is read before
        // anything is written.
        var part: i64 = if size > 32 { 32 } else if size > 16 { 16 } else if size >= 8 { 8 } else if size >= 4 { 4 } else { 1 };
        if part > 1 {
            let second = if size > part { size - part } else { -1 };
            // 17 to 32 bytes take two halves of 16, and so on.
            if op == COPY {
                block_part(s, 0, part, XTMP, false);
                if second >= 0 { block_part(s, second, part, XTMP2, false); }
            } else {
                let byte_value = (ins[s].imm & 255) * 0x0101010101010101;
                if byte_value == 0 { fconst(XTMP, F64, 0); }
                else { m_pool(byte_value); vrm(1, 3, 0, 0x12, XTMP - 16, 0); if part == 32 { m_pool(byte_value); vrm2_broadcast(); } }
            }
            // The start last: what reads the first fields next then finds them in one write.
            if second >= 0 { block_part(d, second, part, if op == COPY { XTMP2 } else { XTMP }, true); }
            block_part(d, 0, part, XTMP, true);
            return;
        }
        if op == FILL {
            for i in size { guest(d, i, RCX); rm(0, 0xc6, 0); e((ins[s].imm & 255) as! u64, 1); }
            return;
        }
        if size == 1 { guest(s, 0, RCX); rm(0, 0x1b6, RAX); guest(d, 0, RCX); rm(0, 0x88 | BYTE, RAX); return; }
    }
    into(RAX, d); alu(0, RAX, R15);
    m_at(RSP, -16); rm(1, 0x89, RAX);
    into(RAX, s);
    if op == COPY { alu(0, RAX, R15); }
    into(RCX, n);
    if op == INIT {
        // The end of the source has to be in the segment.
        alu(0, RAX, RCX);
        m_at(ctx, first_global - cell(segment_cell + ins[v].imm) * 8); rm(1, 0x3b, RAX);
        e(0x870f, 2); oob.push(at as! u32); e(0, 4);
        alu(5, RAX, RCX);
        // From here to the segment.
        let _ = lea_at(RCX);
        rel[rel_at] = (at - 4) as! u32; rel[rel_at + 1] = (RT_SEGMENT + ins[v].imm) as! u32; rel_at += 2;
        alu(0, RAX, RCX);
        into(RCX, n);
    }
    let raw = op != INIT && ins[v].imm != 0;
    call_to(RT + (if op == COPY { if raw { RT_COPY_RAW } else { RT_COPY } } else if op == INIT { RT_INIT } else { if raw { RT_FILL_RAW } else { RT_FILL } }));
}
fn vrm2_broadcast() { // vbroadcastsd ymm15
    vex(2, 5, 0, 0x19, XTMP - 16, 0, 0, 0);
    modrm(XTMP - 16);
}
fn block_part(address: i64, offset: i64, part: i64, r: i64, write: bool) {
    guest(address, offset, RCX);
    let x = r - 16;
    if part == 32 { vrm(1, 4, 0, if write { 0x11 } else { 0x10 }, x, 0); }
    else if part == 16 { vrm(1, 0, 0, if write { 0x11 } else { 0x10 }, x, 0); }
    else if part == 8 { vrm(1, 3, 0, if write { 0x11 } else { 0x10 }, x, 0); }
    else { vrm(1, 2, 0, if write { 0x11 } else { 0x10 }, x, 0); }
}

// 32 bytes of each array at a time. RAX counts up to RCX.
var fails: u32[>..] = [];
// Compares with the limit of the memory.
fn at_limit(r: i64) { if library { m_at(ctx, BOUND); rm(1, 0x3b, r); } else { rr(1, 0x3b, r, R15); } }
fn fail_if(c: i64) { e((0x800f | (c << 8)) as! u64, 2); fails.push(at as! u32); e(0, 4); }
// CRC-32 of blocks of 64 bytes by folding with carryless products, if the
// table is the one of Ethernet and gzip. RAX is the counter and RCX its end.
fn emit_crc(v: i64, w: Wide, base: const i64[8]&, crc_at: i64) {
    let bytes = steps[w.steps]; let table = steps[w.steps + 1];
    let from = base[bytes.from];
    vrr(1, 1, 1, 0x6e, 13, 0, RCX);
    // The table takes 1024 bytes of the constants.
    mb = 0; mx = NOREG; md = 0; mpool = pool.len;
    rm(1, 0x8d, RCX);
    for i in 256 {
        var c: u64 = i as! u64;
        for _ in 8 { c = if (c & 1) != 0 { (c >> 1) ^ 0xedb88320 } else { c >> 1 }; }
        if (i & 1) == 0 { pool.push(c); } else { pool[pool.len - 1] |= c << 32; }
    }
    rr(0, 0x31, RAX, RAX);
    vrr(1, 1, 0, 0xef, 0, 0, 0);
    let next = at;
    m_idx(base[table.from], RAX, 0, table.offset); vrm(1, 6, 0, 0x6f, 1, 0);
    m_idx(RCX, RAX, 0, 0); vrm(1, 5, 0, 0xef, 1, 1);
    vrr(1, 5, 0, 0xeb, 0, 0, 1);
    alu_ri(1, 0, RAX, 32); alu_ri(1, 7, RAX, 1024);
    e(0x820f, 2); e32(next - at - 4);
    vrr(2, 5, 0, 0x17, 0, 0, 0); fail_if(NZ);
    into(RAX, args[ins[v].b]);
    into(RCX, args[crc_at]); vrr(1, 1, 0, 0x6e, 5, 0, RCX);
    vrr(1, 1, 1, 0x7e, 13, 0, RCX);
    for i in 4 { m_idx(from, RAX, 0, bytes.offset as i64 + i * 16); vrm(1, 2, 0, 0x6f, 1 + i, 0); }
    vrr(1, 1, 0, 0xef, 1, 1, 5);
    let start = short(-1);
    let top = at;
    pair_const(0, 0x154442bd4, 0x1c6e41596);
    for i in 4 {
        fold(1 + i, 0);
        m_idx(from, RAX, 0, bytes.offset as i64 + i * 16); vrm(1, 1, 0, 0xef, 1 + i, 1 + i);
    }
    land(start);
    alu_ri(1, 0, RAX, 64);
    rr(1, 0x3b, RAX, RCX);
    e(0x820f, 2); e32(top - at - 4);
    pair_const(0, 0x1751997d0, 0x0ccaa009e);
    for i in 3 { fold(1, 0); vrr(1, 1, 0, 0xef, 1, 1, 2 + i); }
    // 128 bits to 64 to 32.
    pair_const(3, 0xffffffff, 0xffffffff);
    product(2, 1, 0, 0x10);
    vrr(1, 1, 0, 0x73, 3, 1, 1); e(8, 1);
    vrr(1, 1, 0, 0xef, 1, 1, 2);
    pair_const(0, 0x163cd6124, 0);
    vrr(1, 1, 0, 0x73, 3, 2, 1); e(4, 1);
    vrr(1, 1, 0, 0xdb, 1, 1, 3);
    product(1, 1, 0, 0);
    vrr(1, 1, 0, 0xef, 1, 1, 2);
    pair_const(0, 0x1db710641, 0x1f7011641);
    vrr(1, 1, 0, 0xdb, 2, 1, 3);
    product(2, 2, 0, 0x10);
    vrr(1, 1, 0, 0xdb, 2, 2, 3);
    product(2, 2, 0, 0);
    vrr(1, 1, 0, 0xef, 1, 1, 2);
    vrr(3, 1, 0, 0x16, 1, 0, RCX); e(1, 1);
}
fn pair_const(r: i64, low: i64, high: i64) {
    mb = 0; mx = NOREG; md = 0; mpool = pool.len;
    pool.push(low as! u64); pool.push(high as! u64);
    vrm(1, 2, 0, 0x6f, r, 0);
}
fn product(d: i64, a: i64, b: i64, parts: i64) { vrr(3, 1, 0, 0x44, d, a, b); e(parts as! u64, 1); }
fn fold(x: i64, by: i64) { product(5, x, by, 0); product(x, x, by, 0x11); vrr(1, 1, 0, 0xef, x, x, 5); }
fn emit_wide(v: i64) {
    let w = wides[ins[v].imm];
    let size: i64 = w.size;
    let first: i64 = args[ins[v].b];
    let limit_at: i64 = ins[v].b as i64 + 1; let base_at = limit_at + w.limits; let check_at = base_at + w.bases; let splat_at = check_at + w.checks;
    let per = if w.crc { 64 } else { 32 / size };
    fails.clear();
    // Bases that are in slots take registers for the time.
    var base: i64[8] = [R15; 8];
    var taken: i64 = (1 << RAX) | (1 << RCX) | (1 << RSP) | (1 << R15);
    for k in ins[v].c { let h = where(args[ins[v].b as i64 + k]); if h >= 0 && h < 16 { taken |= 1 << h; } }
    var borrowed: i64 = 0; var n: i64 = 0;
    for k in w.bases {
        let h = where(args[base_at + k]);
        base[k + 1] = h;
        let raw = ((w.raws >> (k + 1)) & 1) != 0;
        if h < 32 && !raw { continue; }
        var r: i64 = 2;
        while ((taken >> r) & 1) != 0 { r += 1; }
        taken |= 1 << r; borrowed |= 1 << r;
        n += 1;
        m_at(RSP, n * -8); rm(1, 0x89, r);
        into(r, args[base_at + k]);
        if raw { rr(1, 0x03, r, R15); }
        base[k + 1] = r;
    }
    for k in w.limits {
        let y: i64 = args[limit_at + k];
        if k == 0 { into(RCX, y); if !is_const(y) { at_limit(RCX); fail_if(A); } continue; }
        let r = reg_of(y, RAX);
        if !is_const(y) { at_limit(r); fail_if(A); }
        rr(1, 0x3b, RCX, r); rr(1, 0x47 | E0F, RCX, r);
    }
    // The end is a whole number of steps behind the start.
    if is_const(first) && ins[first].imm == 0 { alu_ri(1, 4, RCX, 0 - per); fail_if(Z); }
    else {
        into(RAX, first);
        rr(1, 0x2b, RCX, RAX); fail_if(B);
        alu_ri(1, 4, RCX, 0 - per); fail_if(Z);
        rr(1, 0x03, RCX, RAX);
    }
    for k in w.checks {
        let y: i64 = args[check_at + k]; let more: i64 = checks_of[w.args as i64 + k];
        if more == 0 && is_reg(y) { at_limit(where(y)); }
        else { into(RAX, y); if more != 0 { alu_ri(1, 0, RAX, more); } at_limit(RAX); }
        fail_if(A);
    }
    for k in w.pairs {
        let q = pairs[w.apart as i64 + k];
        mov_rr(1, RAX, base[q.store]); rr(1, 0x2b, RAX, base[q.other]);
        // Not 1 to 31 bytes behind, or that far away on either side.
        let more = q.distance as i64 + (if q.both { 31 } else { -1 });
        if more != 0 { alu_ri(1, 0, RAX, more); }
        alu_ri(1, 7, RAX, if q.both { 62 } else { 30 }); fail_if(BE);
    }
    for k in if w.crc { 0 } else { w.splats as i64 } {
        let r = 15 - k;
        let x = reg_of(args[splat_at + k], RAX);
        vrr(1, 1, 1, 0x6e, r, 0, x);
        let code: i64[4] = [0x78, 0x79, 0x58, 0x59];
        vrr(2, 5, 0, code[ctz(size as! u64)], r, 0, r);
    }
    into(RAX, first);
    if w.crc { emit_crc(v, w, base, splat_at); }
    else {
    let top = at;
    for k in w.count {
        let s = steps[w.steps as i64 + k]; let op: i64 = s.op;
        if op == V_NONE { continue; }
        let x: i64 = s.x; let y: i64 = s.y;
        if s.from >= 0 { m_idx(base[s.from], RAX, ctz(size as! u64), s.offset); }
        if op == V_LOAD { vrm(1, 6, 0, 0x6f, s.d, 0); }
        else if op == V_STORE { vrm(1, 6, 0, 0x7f, x, 0); }
        else if shifts(op) { vrr(1, 5, 0, 0x70 + ctz(size as! u64), if op == V_SHL { 6 } else if op == V_SHR { 2 } else { 4 }, s.d, x); e(y as! u64, 1); }
        else if s.from >= 0 { vrm(1, 5, 0, op, s.d, x); }
        else { vrr(1, 5, 0, op, s.d, x, y); }
    }
    alu_ri(1, 0, RAX, per);
    rr(1, 0x3b, RAX, RCX);
    e(0x820f, 2); e32(top - at - 4);
    }
    if fails.len > 0 {
        let over = short(-1);
        for x in fails { patch32(x, at - x - 4); }
        into(RAX, first);
        if w.crc { into(RCX, args[splat_at]); }
        land(over);
    }
    n = 0;
    for r in 16 { if ((borrowed >> r) & 1) != 0 { n += 1; m_at(RSP, n * -8); rm(1, 0x8b, r); } }
    done(v, RAX);
}

fn type_float(t: i64) -> bool { return t == F32 || t == F64; }
fn emit_call(v: i64) {
    let x .= ins[v];
    let index: i64 = x.op;
    if index == CALLI {
        // RAX = the function's address, after its type is checked.
        into(RAX, x.a);
        mov_ri(RCX, canon[x.imm]);
        call_to(RT + RT_TABLE);
        // Setting up the arguments may use RAX.
        m_at(RSP, -8); rm(1, 0x89, RAX);
    }
    var s: i64 = 0; var ni: i64 = 0; var nf: i64 = 0;
    for k in x.c {
        let y: i64 = args[(x.b as i64) + k];
        add_move(flat_loc(k, is_float(y), s, ni, nf, OUTGOING), y);
    }
    do_moves();
    if x.bits == TAIL {
        let up = frame + pushes * 8;
        leave();
        if index == CALLI { m_at(RSP, -8 - up); rm(0, 0xff, 4); } else { jump_to(0xe9, x.imm); }
        return;
    }
    if index == CALLI { m_at(RSP, -8); rm(0, 0xff, 2); } else { call_to(x.imm); }
    if throws() && (index == CALLI || x.imm >= imports.len) {
        var q: i64 = x.next;
        while q != 0 && ins[q].op == RESULT { q = ins[q].next; }
        // A try_table around it has a branch of its own.
        if ins[q].op != THREW { e(0x820f, 2); thrown.push(at as! u32); e(0, 4); }
    }
    let t = types[if index == CALL { funcs[x.imm] as i64 } else { x.imm }];
    if t.nr == 1 && x.ty != 0 {
        if uses[v] > 0 { let r = if is_float(v) { 16 } else { ARG_REGS[0] as i64 }; done(v, r); }
    } else if t.nr > 0 {
        s = 0; ni = 0; nf = 0;
        var q: i64 = x.next;
        for i in t.nr {
            let ty: i64 = tys[t.results + i];
            for _ in if ty == V128 { 2 } else { 1 } {
                let from = flat_loc(0, type_float(ty), s, ni, nf, OUTGOING);
                if uses[q] > 0 && home[q] >= 0 && home[q] != from { moves.push(Move { to: home[q] as! u32, from: from as! i32, value: 0, done: false }); }
                q = ins[q].next;
            }
        }
        do_moves();
        q = x.next;
        for i in t.nr { for _ in if tys[t.results + i] == V128 { 2 } else { 1 } {
            if uses[q] > 0 && saved[q] != 0 && home[q] < 32 { store_loc(SLOT + saved[q] - 1, home[q]); }
            q = ins[q].next;
        } }
    }
    let here = start[v];
    while next_reload < reloads.len && reloads[next_reload].at < here { next_reload += 1; }
    while next_reload < reloads.len && reloads[next_reload].at == here {
        let r = reloads[next_reload];
        next_reload += 1;
        // A result of the call may have taken the register.
        if where(r.value) == r.reg && until[r.value] > r.at { load_loc(r.reg, SLOT + saved[r.value] - 1); }
    }
}

// Traps because of a number that has no whole number of this size, or is none.
// The byte behind the trap tells the handler which.
fn no_number(x: i64, double: bool) {
    vrr(1, if double { 1 } else { 0 }, 0, 0x2e, x - 16, 0, x - 16);
    let none = short(PAR); e(0x0ecc, 2); land(none); e(0xcc, 1);
}
fn number_unless(c: i64, x: i64, double: bool) { let ok = short(c); no_number(x, double); land(ok); }
fn fcode(double: bool) -> i64 { return if double { 3 } else { 2 }; }
fn emit_truncate(v: i64, op: i64) {
    // 0xe0 to 0xe7 saturate, 0xa8 to 0xab and 0xae to 0xb1 trap.
    let sat = op >= 0xe0;
    let k = if sat { op - 0xe0 } else if op <= 0xab { op - 0xa8 } else { op - 0xae + 4 };
    let double = (k & 2) != 0;
    let unsigned = (k & 1) != 0;
    let wide = k >= 4;
    let pp = fcode(double);
    let cmp_pp: i64 = if double { 1 } else { 0 };
    let x = reg_of(ins[v].a, XTMP);
    let d = target(v);
    if !wide {
        vrr(1, pp, 1, 0x2c, RAX, 0, x - 16);
        if sat {
            // NaN and values beyond 64 bits give the lowest number.
            let top: i64 = if unsigned { 0xffffffff } else { 0x7fffffff };
            let low: i64 = if unsigned { 0 } else { -2147483648 };
            vrr(1, cmp_pp, 0, 0x2e, x - 16, 0, x - 16);
            let number = short(PAR ^ 1);
            rr(0, 0x31, RAX, RAX);
            let end = short(-1);
            land(number);
            m_pool(if double { 0x41f0000000000000 } else { 0x4f800000 });
            vrm(1, cmp_pp, 0, 0x2e, x - 16, 0);
            let small = short(B);
            mov_ri(RAX, top);
            land(small);
            mov_ri(RCX, top); rr(1, 0x3b, RAX, RCX); rr(1, 0x4f | E0F, RAX, RCX);
            mov_ri(RCX, low); rr(1, 0x3b, RAX, RCX); rr(1, 0x4c | E0F, RAX, RCX);
            land(end);
        } else {
            if unsigned { mov_rr(0, RCX, RAX); } else { rr(1, 0x63, RCX, RAX); }
            rr(1, 0x3b, RCX, RAX);
            number_unless(Z, x, double);
        }
        mov_rr(0, d, RAX);
        done(v, d);
        return;
    }
    let two63: i64 = if double { 0x43e0000000000000 } else { 0x5f000000 };
    let minus: i64 = if double { 0xc3e0000000000000 as! i64 } else { 0xdf000000 };
    if sat {
        vrr(1, cmp_pp, 0, 0x2e, x - 16, 0, x - 16);
        let number = short(PAR ^ 1);
        rr(0, 0x31, RAX, RAX);
        let end = short(-1);
        land(number);
        if unsigned {
            fconst(XTMP2, F64, 0);
            vrr(1, pp, 0, 0x5f, XTMP2 - 16, x - 16, XTMP2 - 16); // at least 0
            m_pool(two63); vrm(1, cmp_pp, 0, 0x2e, XTMP2 - 16, 0);
            let big = short(AE);
            vrr(1, pp, 1, 0x2c, RAX, 0, XTMP2 - 16);
            let end2 = short(-1);
            land(big);
            m_pool(two63); vrm(1, pp, 0, 0x5c, XTMP2 - 16, XTMP2 - 16);
            m_pool(two63); vrm(1, cmp_pp, 0, 0x2e, XTMP2 - 16, 0);
            mov_ri(RAX, -1);
            let end3 = short(AE);
            vrr(1, pp, 1, 0x2c, RAX, 0, XTMP2 - 16);
            rr(1, 0xba | E0F, 7, RAX); e(63, 1);
            land(end2); land(end3);
        } else {
            m_pool(two63); vrm(1, cmp_pp, 0, 0x2e, x - 16, 0);
            mov_ri(RAX, 0x7fffffffffffffff);
            let end2 = short(AE);
            vrr(1, pp, 1, 0x2c, RAX, 0, x - 16);
            land(end2);
        }
        land(end);
    } else if unsigned {
        m_pool(two63); vrm(1, cmp_pp, 0, 0x2e, x - 16, 0);
        let big = short(AE);
        vrr(1, pp, 1, 0x2c, RAX, 0, x - 16); // -0.5 gives 0
        rr(1, 0x85, RAX, RAX);
        number_unless(GE, x, double);
        let end = short(-1);
        land(big);
        m_pool(two63); vrm(1, pp, 0, 0x5c, XTMP2 - 16, x - 16);
        vrr(1, pp, 1, 0x2c, RAX, 0, XTMP2 - 16);
        rr(1, 0x85, RAX, RAX);
        number_unless(GE, x, double);
        rr(1, 0xba | E0F, 7, RAX); e(63, 1);
        land(end);
    } else {
        vrr(1, pp, 1, 0x2c, RAX, 0, x - 16);
        alu_ri(1, 7, RAX, 1);
        let fine = short(1); // no overflow, so it isn't the lowest number
        m_pool(minus); vrm(1, cmp_pp, 0, 0x2e, x - 16, 0);
        let bad = short(NZ);
        let good = short(PAR ^ 1);
        land(bad);
        no_number(x, double);
        land(good); land(fine);
    }
    move_reg(d, RAX);
    done(v, d);
}
fn emit_float(v: i64, op: i64) {
    let double = op >= 0x99;
    let k = op - (if double { 0x99 } else { 0x8b });
    let pp = fcode(double);
    let d = target(v);
    let a: i64 = ins[v].a; let b: i64 = ins[v].b;
    let ty = if double { F64 } else { F32 };
    let sign: i64 = if double { 0x8000000000000000 as! i64 } else { 0x80000000 };
    let x = reg_of(a, XTMP);
    if k == 0 || k == 1 {
        fconst(XTMP2, ty, if k == 0 { ~sign & (if double { -1 } else { 0xffffffff }) } else { sign });
        vrr(1, 0, 0, if k == 0 { 0x54 } else { 0x57 }, d - 16, x - 16, XTMP2 - 16);
    } else if k >= 2 && k <= 5 {
        let mode: i64[4] = [10, 9, 11, 8];
        vrr(3, 1, 0, if double { 0x0b } else { 0x0a }, d - 16, x - 16, x - 16);
        e(mode[k - 2] as! u64, 1);
    } else if k == 6 { vrr(1, pp, 0, 0x51, d - 16, x - 16, x - 16); }
    else if k <= 10 {
        let code: i64[4] = [0x58, 0x5c, 0x59, 0x5e];
        vex_rv(pp, code[k - 7], d, x, b);
    } else if k <= 12 {
        // Equal operands are zeros, whose signs decide. NaN goes through add.
        let y = reg_of(b, XTMP2);
        vrr(1, if double { 1 } else { 0 }, 0, 0x2e, x - 16, 0, y - 16);
        let differ = short(NZ);
        let nan = short(PAR);
        vrr(1, 0, 0, if k == 11 { 0x56 } else { 0x54 }, XTMP - 16, x - 16, y - 16);
        let end = short(-1);
        land(nan);
        vrr(1, pp, 0, 0x58, XTMP - 16, x - 16, y - 16);
        let end2 = short(-1);
        land(differ);
        vrr(1, pp, 0, if k == 11 { 0x5d } else { 0x5f }, XTMP - 16, x - 16, y - 16);
        land(end); land(end2);
        move_reg(d, XTMP);
    } else {
        let y = reg_of(b, XTMP2);
        // The sign of y with the rest of x.
        let bits: i64 = if double { 1 } else { 0 };
        vrr(1, 1, bits, 0x7e, x - 16, 0, RAX);
        vrr(1, 1, bits, 0x7e, y - 16, 0, RCX);
        let n: i64 = if double { 63 } else { 31 };
        rr(bits, 0xba | E0F, 6, RAX); e(n as! u64, 1);
        rr(bits, 0xc1, 5, RCX); e(n as! u64, 1);
        rr(bits, 0xc1, 4, RCX); e(n as! u64, 1);
        rr(bits, 0x0b, RAX, RCX);
        vrr(1, 1, bits, 0x6e, d - 16, 0, RAX);
    }
    done(v, d);
}
fn emit_convert(v: i64, op: i64) {
    let a: i64 = ins[v].a;
    let d = target(v);
    if op == 0xa7 { op_rv(0, 0x8b, d, a); }
    else if op == 0xac || op == 0xc4 { op_rv(1, 0x63, d, a); }
    else if op == 0xc0 || op == 0xc2 { let x = reg_of(a, RAX); rr(if op == 0xc2 { 1 } else { 0 }, 0xbe | E0F | BYTE, d, x); }
    else if op == 0xc1 || op == 0xc3 { let x = reg_of(a, RAX); rr(if op == 0xc3 { 1 } else { 0 }, 0xbf | E0F, d, x); }
    else if op == 0xb6 { let x = reg_of(a, XTMP); vrr(1, 3, 0, 0x5a, d - 16, x - 16, x - 16); }
    else if op == 0xbb { let x = reg_of(a, XTMP); vrr(1, 2, 0, 0x5a, d - 16, x - 16, x - 16); }
    else if op == 0xbc || op == 0xbd { let x = reg_of(a, XTMP); vrr(1, 1, op - 0xbc, 0x7e, x - 16, 0, d); }
    else if op == 0xbe || op == 0xbf { let x = reg_of(a, RAX); vrr(1, 1, op - 0xbe, 0x6e, d - 16, 0, x); }
    else {
        let double = op >= 0xb7;
        let k = op - (if double { 0xb7 } else { 0xb2 });
        let pp = fcode(double);
        let x = reg_of(a, RAX);
        // The rest of the result comes from a register that nothing here writes.
        var rest: i64 = 16;
        while rest < XTMP && ((used_regs >> rest) & 1) != 0 { rest += 1; }
        if rest >= XTMP2 { fconst(XTMP, F64, 0); rest = XTMP; }
        rest -= 16;
        if k == 0 { vrr(1, pp, 0, 0x2a, d - 16, rest, x); }
        else if k <= 2 || ins[a].bits < 64 { vrr(1, pp, 1, 0x2a, d - 16, rest, x); }
        else {
            rr(1, 0x85, x, x);
            let negative = short(8);
            vrr(1, pp, 1, 0x2a, d - 16, rest, x);
            let end = short(-1);
            land(negative);
            // Half of it, with the lost bit kept for rounding.
            if x != RAX { mov_rr(1, RAX, x); }
            mov_rr(0, RCX, RAX);
            alu_ri(0, 4, RCX, 1);
            rr(1, 0xd1, 5, RAX);
            rr(1, 0x0b, RAX, RCX);
            vrr(1, pp, 1, 0x2a, d - 16, rest, RAX);
            vrr(1, pp, 0, 0x58, d - 16, d - 16, d - 16);
            land(end);
        }
    }
    done(v, d);
}

fn copies_here() {
    while next_copy < copies.len && copies[next_copy].at <= now {
        let c .= copies[next_copy];
        if c.load && c.until >= c.at {
            let same = cmp_at == at;
            load_loc(c.reg, SLOT - 1 + saved[c.value]);
            if same { cmp_at = at; } // loads keep the flags
        }
        copy_of[c.value] = next_copy as! u32;
        next_copy += 1;
    }
}
fn emit_lanes(v: i64) {
    let code = ins[v].imm; let b: i64 = ins[v].b; let c: i64 = ins[v].c; let d = target(v);
    if code == MOVE { into(d, b); done(v, d); return; }
    let map = (code >> 16) & 255; let pp = (code >> 8) & 255; let w = (code >> 40) & 1; let op = code & 255;
    var last = ((code >> 24) & 511) - 1;
    if (code & BACK) != 0 { vrr(map, pp, w, op, reg_of(b, XTMP) - 16, 0, d); }
    else if (code & BY) != 0 { vrr(map, pp, w, op, (code >> 44) & 7, d - 16, reg_of(b, XTMP) - 16); }
    else {
        let to = d & 15;
        if c != 0 { last = (reg_of(c, XTMP) - 16) << 4; }
        let a = if ins[v].a == 0 { 0 } else { reg_of(ins[v].a, XTMP2) - 16 };
        let pooled = d >= 16 && is_const(b) && ins[b].ty == V128 && (ins[b].imm != 0 || c != 0);
        if home[b] == FOLDED || pooled || (d >= 16 && where(b) >= BROAD) {
            if pooled { wide_pool(ins[b].imm); } else if home[b] == FOLDED { operand(b, RCX); } else { loc_mem(where(b)); }
            if last >= 0 { mtail = 1; }
            vrm(map, pp, w, op, to, a);
            mtail = 0;
        }
        else { vrr(map, pp, w, op, to, a, if is_float(b) { reg_of(b, XTMP) - 16 } else { reg_of(b, RAX) }); }
    }
    if last >= 0 { e(last as! u64, 1); }
    done(v, d);
}
fn emit_value(v: i64) {
    let op: i64 = ins[v].op;
    now = start[v];
    copies_here();
    if home[v] == FOLDED || home[v] == AGAIN { return; }
    if uses[v] == 0 && !is_effect(op) { return; }
    if op >= LOAD16 && op <= 0x35 { emit_load(v, op); }
    else if op >= 0x36 && op <= STORE16 { emit_store(v, op); }
    else if op >= 0x67 && op <= 0x8a { emit_int(v, op); }
    else if is_compare(op) { emit_compare(v); }
    else if op == HOST { let d = target(v); let x = reg_of(ins[v].a, RAX); m_idx(R15, x, 0, 0); rm(1, 0x8d, d); done(v, d); }
    else if op == CHECK {
        let r = reg_of(ins[v].a, RAX);
        if ins[v].b != 0 { rr(1, 0x3b, r, reg_of(ins[v].b, RCX)); } else { at_limit(r); }
        e(0x870f, 2); oob.push(at as! u32); e(0, 4);
        if r == RAX { checked_at = at; checked = ins[v].a; }
    }
    else if op == CALL || op == CALLI { emit_call(v); }
    else if op == TGET || op == TSET {
        let x = reg_of(ins[v].a, RCX);
        alu_ri(0, 7, x, ins[v].imm >> 32);
        let ok = short(B); e(0x06cc, 2); land(ok);
        mov_rr(0, RAX, x); rr(1, 0xf7, 3, RAX);
        let r = if op == TGET { target(v) } else { reg_of(ins[v].b, RCX) };
        m_idx(ctx, RAX, 3, first_global - (ins[v].imm & 0xffffffff) * 8);
        rm(1, if op == TGET { 0x8b } else { 0x89 }, r);
        if op == TGET { done(v, r); }
    }
    else if op == GGET {
        let d = target(v);
        m_at(ctx, first_global - ins[v].imm * 8);
        if d >= 16 { vrm(1, 3, 0, 0x10, d - 16, 0); } else { rm(1, 0x8b, d); }
        done(v, d);
    }
    else if op == GSET {
        let x: i64 = ins[v].a;
        let to = first_global - ins[v].imm * 8;
        if is_const(x) && fits32(ins[x].imm) { m_at(ctx, to); rm(1, 0xc7, 0); e32(ins[x].imm); return; }
        let r = reg_of(x, if is_float(x) { XTMP } else { RAX });
        m_at(ctx, to);
        if r >= 16 { vrm(1, 3, 0, 0x11, r - 16, 0); } else { rm(1, 0x89, r); }
    }
    else if op == MEMSIZE { let d = target(v); m_at(ctx, MEMORY_SIZE); rm(1, 0x8b, d); done(v, d); }
    else if op == MEMGROW { into(RAX, ins[v].a); call_to(RT + RT_GROW); done(v, RAX); }
    else if op == SELECT { emit_select(v); }
    else if op == COPY || op == FILL || op == INIT { emit_block_move(v, op); }
    else if op == LANES { emit_lanes(v); }
    else if op == WIDE { emit_wide(v); }
    else if op == LOW { let d = target(v); let s = reg_of(ins[v].b, RCX); let x = reg_of(ins[v].a, RAX); vrr(2, 0, if ins[v].ty == I64 { 1 } else { 0 }, 0xf5, d, s, x); done(v, d); }
    else if op == BSWAP {
        let d = target(v); let w: i64 = if ins[v].ty == I64 { 1 } else { 0 };
        into(d, ins[v].a); head(w, 0xc8 | (d & 7) | E0F, 0, 0, d); done(v, d);
    }
    else if op == SECOND { done(v, RCX); }
    else if op == PARAM || op == RESULT {}
    else if op >= 0x8b && op <= 0xa6 { emit_float(v, op); }
    else if op >= 0xe0 || (op >= 0xa8 && op <= 0xab) || (op >= 0xae && op <= 0xb1) { emit_truncate(v, op); }
    else if op >= 0xa7 && op <= 0xc4 { emit_convert(v, op); }
    else { fail("no code for", op); }
}

// Returns what a block returns, on the path of one of the jumps to it.
fn ret(b: i64, idx: i64) {
    let x .= blocks[b];
    var s: i64 = 0; var ni: i64 = 0; var nf: i64 = 0;
    for k in x.e1 {
        var v: i64 = args[(x.e0 as i64) + k];
        let float = is_float(v);
        if idx >= 0 && ins[v].op == PHI && ins[v].bb == b { v = phi_ops[ins[v].imm + idx]; }
        add_move(flat_loc(k, float, s, ni, nf, INCOMING), v);
    }
    do_moves();
    epilogue();
}
fn epilogue() {
    // Taking down the frame clears the carry flag.
    if throws() && (early || frame == 0) { e(0xf8, 1); }
    if !early { leave(); }
    e(0xc3, 1);
}
fn unwind() { leave(); e(0xc3f9, 2); }
fn leave() {
    if frame > 0 { alu_ri(1, 0, RSP, frame); }
    for r in [14, 13, 12, 5, 3] { if ((used_regs >> r) & 1) != 0 { pop_r(r); } }
}
// A block that only returns. Jumps to it return themselves where they can.
fn is_ret(b: i64) -> bool { return blocks[b].term == RET && block_len[b] == 0 && blocks[b].preds > 1; }
fn go(id: i64, next: i64, via: i64 = 0) {
    path_moves(via);
    let to: i64 = edges[id].to;
    if is_ret(to) {
        returned[to] += 1;
        ret(to, edges[id].idx);
        return;
    }
    edge_moves(id);
    if edges[id].to != next { jmp(edges[id].to); }
}
fn emit_end(b: i64, next: i64) {
    let x .= blocks[b];
    let via: i64 = x.via;
    if x.term == JMP { go(x.e0, next, via); }
    else if x.term == BR {
        let t: i64 = x.e0; let f: i64 = x.e1;
        if bare[b] != 0 {
            // One side leaves the function, the other one goes on.
            let out_first = bare_exit(t);
            let out_edge = if out_first { t } else { f }; let on = if out_first { f } else { t };
            if is_ret(edges[out_edge].to) { jump_if(x.cond, !out_first, 0); go(out_edge, -1); land_ends(0, ends.len); }
            else { jump_if(x.cond, out_first, edges[out_edge].to); }
            if bare[edges[on].to] == 0 { prologue(block_end[b]); }
            go(on, next);
            return;
        }
        let mt = path_has_moves(via, t); let mf = path_has_moves(via, f);
        if !mt && edges[t].to != next || !mt && mf { jump_if(x.cond, true, edges[t].to); go(f, next, via); return; }
        if !mf { jump_if(x.cond, false, edges[f].to); go(t, next, via); return; }
        jump_if(x.cond, false, 0);
        go(t, -1, via);
        land_ends(0, ends.len);
        go(f, next, via);
    }
    else if x.term == SWITCH {
        let n: i64 = x.e1;
        let list: i64 = x.e0;
        var r = reg_of(x.cond, if x.within { RCX } else { RAX });
        let first = tables.len;
        // Edges with moves get a landing place behind the jump.
        if !x.within {
            alu_ri(0, 7, r, n - 1);
            mov_ri_flags(RCX, n - 1);
            rr(0, 0x42 | E0F, RCX, r);
            r = RCX;
        }
        e(0x058d48, 3); // lea rax, [rip + table]
        let base = at;
        e(0, 4);
        m_idx(RAX, r, 2, 0); rm(1, 0x63, RCX);
        rr(1, 0x03, RAX, RCX);
        rr(0, 0xff, 4, RAX);
        tables.push(Jump { pos: base as! u32, bb: (0 - n) as! u32 });
        for i in n {
            let id: i64 = args[list + i];
            if !edge_has_moves(id) { tables.push(Jump { pos: 0, bb: edges[id].to }); continue; }
            var j: i64 = 0;
            while args[list + j] != id { j += 1; }
            if j < i { tables.push(tables[first + 1 + j]); continue; }
            tables.push(Jump { pos: at as! u32, bb: 0 });
            edge_moves(id); jmp(edges[id].to);
        }
    }
    else if x.term == RET {
        // Not behind a call that took this function's place.
        if ins[x.last].bits != TAIL || ins[x.last].op != CALL && ins[x.last].op != CALLI { ret(b, -1); }
    }
    else if x.term == UNWIND { unwind(); }
    else { e(0x0b0f, 2); }
}

// The order of the code: the paths that run most often fall from block to block.
// A loop runs about eight times, a branch goes each way half of the time, and never
// to a trap. Edges join blocks to rows, the busiest edges first.
const GONE: u32 = 0xffffffff;
struct Way { from: u32, to: u32, next: u32 }
var ways: Way[>..] = [];
var ways_of: u32[64] = [0; 64]; var ways_end: u32[64] = [0; 64]; // lists of edges, by how often they run
var often: i64[>..] = [];
var behind: u32[>..] = []; var before: u32[>..] = []; // the neighbours in a row, plus 1
var row_end: u32[>..] = []; // the other end of a row, for both ends
// Whether a loop goes on from a block: some path comes back to its start.
var goes_back: bool[>..] = [];
fn stays(b: i64, e: i64) -> bool {
    let l: i64 = blocks[b].loop_id; let to: i64 = edges[e].to;
    return to == loops[l].header || to > b && to <= loops[l].last && (goes_back[to] || blocks[to].loop_id != l);
}
// Blocks that do nothing are for the rare case more often than not.
fn short_way(e: i64) -> bool { let b .= blocks[edges[e].to]; return b.first == 0 && b.term == JMP; }
fn leaves(b: i64, e: i64) -> bool { return blocks[b].loop_id != 0 && !stays(b, e); }
fn way(b: i64, e: i64, n: i64) {
    let to: i64 = edges[e].to;
    if to > b { often[to] += if loops[blocks[to].loop_id].header == to { min(n * 8, 1 << 55) } else { n }; }
    var k = 63 - clz((n | 1) as! u64);
    // A test at the start of a loop is best at its end.
    if to <= b && blocks[to].term == BR && leaves(to, blocks[to].e0) != leaves(to, blocks[to].e1) { k += 1; }
    let id = ways.len as! u32;
    ways.push(Way { from: b as! u32, to: to as! u32, next: 0 });
    if ways_of[k] == 0 { ways_of[k] = id; } else { ways[ways_end[k]].next = id; }
    ways_end[k] = id;
}
// Blocks behind all others that aren't cold.
fn apart(b: i64) -> bool { return bare[b] == 2 || is_ret(b); }
fn layout() {
    let n = blocks.len;
    order.clear(); ways.clear(); ways.push(Way { from: 0, to: 0, next: 0 });
    for i in 64 { ways_of[i] = 0; }
    often.clear(); often.resize(n, 0); often[0] = 1 << 24;
    behind.clear(); behind.resize(n, 0); before.clear(); before.resize(n, 0); row_end.clear();
    goes_back.clear(); goes_back.resize(n, false);
    var i = n;
    while i > 0 {
        i -= 1;
        let b .= blocks[i];
        if b.loop_id == 0 { continue; }
        if b.term == JMP { goes_back[i] = stays(i, b.e0); }
        else if b.term == BR { goes_back[i] = stays(i, b.e0) || stays(i, b.e1); }
        else if b.term == SWITCH { for k in b.e1 { if stays(i, args[(b.e0 as i64) + k]) { goes_back[i] = true; break; } } }
    }
    for i in blocks.len { let b .= blocks[i];
        row_end.push(i as! u32);
        if gone(i) { continue; }
        let f = often[i];
        if b.term == JMP { way(i, b.e0, f); }
        else if b.term == BR {
            let t: i64 = b.e0; let e: i64 = b.e1;
            var part = f / 2;
            if leaves(i, t) != leaves(i, e) { part = if leaves(i, t) { f / 8 } else { f - f / 8 }; }
            else if short_way(t) != short_way(e) { part = if short_way(t) { f * 3 / 8 } else { f - f * 3 / 8 }; }
            if ins[b.cond].op == THREW { part = f >> 6; }
            if blocks[edges[t].to].cold { part = 0; } else if blocks[edges[e].to].cold { part = f; }
            if edges[t].to < edges[e].to { way(i, t, part); way(i, e, f - part); } else { way(i, e, f - part); way(i, t, part); }
        }
        else if b.term == SWITCH { for k in b.e1 { let e: i64 = args[(b.e0 as i64) + k]; if edges[e].to > i { often[edges[e].to] += f / b.e1; } } }
    }
    var k: i64 = 64;
    while k > 0 {
        k -= 1;
        var w: i64 = ways_of[k];
        while w != 0 {
            let x = ways[w];
            w = x.next;
            // From the end of a row to the start of another one.
            let from: i64 = x.from; let to: i64 = x.to; let head: i64 = row_end[from]; let tail: i64 = row_end[to];
            if behind[from] != 0 || before[to] != 0 || head == to || blocks[to].cold || blocks[from].cold || apart(to) { continue; }
            behind[from] = (to + 1) as! u32; before[to] = (from + 1) as! u32;
            row_end[head] = tail as! u32; row_end[tail] = head as! u32;
        }
    }
    for i in blocks.len { let b .= blocks[i];
        if b.cold || row_end[i] == GONE || apart(i) || gone(i) { continue; }
        var on = i;
        while before[on] != 0 { on = before[on] as i64 - 1; }
        while true {
            order.push(on as! u32); row_end[on] = GONE;
            if behind[on] == 0 { break; }
            on = behind[on] as i64 - 1;
        }
    }
    for i in blocks.len { if !blocks[i].cold && apart(i) && !gone(i) { order.push(i as! u32); } }
    for i in blocks.len { if blocks[i].cold && !gone(i) { order.push(i as! u32); } }
}

// The registers of the caller are saved behind the tests at the start of a
// function that end it early. Until there parameters are where they arrive.
var early = false;
var bare: u8[>..] = []; // 1 for blocks before that, 2 for those that return
var returned: u32[>..] = []; // jumps to a block that returned instead
fn plain(b: i64) -> bool {
    for k in block_len[b] {
        let v: i64 = seq[block_seq[b] as i64 + k];
        let op: i64 = ins[v].op;
        if op == PARAM || op == CONST || home[v] == FOLDED { continue; }
        if !((op >= 0x28 && op <= 0x3e) || (op >= 0x45 && op <= 0xc4 && !is_div(op)) || op == SELECT || op == GGET || op == GSET || op == BSWAP || op == LOW) { return false; }
        if ins[v].ty == 0 || uses[v] == 0 { continue; }
        let h: i64 = home[v];
        if h < 0 || h >= 32 || saved[v] != 0 || ((CALLEE_SAVED >> h) & 1) != 0 { return false; }
        for loc, i in param_loc {
            let x: i64 = seq[i];
            if last[x] > start[v] && (h == loc || h == home[x]) { return false; }
        }
    }
    for c in copies[1..] { if c.at >= block_pos[b] && c.at <= block_end[b] { return false; } }
    return true;
}
// Whether an edge leaves the function without a call.
fn bare_exit(e: i64) -> bool {
    let to: i64 = edges[e].to; let b .= blocks[to];
    if is_ret(to) || (b.term == TRAP && block_len[to] == 0) { return true; }
    return b.preds == 1 && (b.term == RET || (b.term == JMP && is_ret(edges[b.e0].to))) && plain(to);
}
fn find_early() {
    bare.clear(); bare.resize(blocks.len, 0);
    if (used_regs & CALLEE_SAVED) == 0 && out_words + all_slots() == 0 { return; }
    var b: i64 = 0;
    while blocks[b].term == BR && blocks[b].via == 0 && blocks[b].loop_id == 0 && plain(b) {
        let t: i64 = blocks[b].e0; let f: i64 = blocks[b].e1;
        let first = bare_exit(t);
        if first == bare_exit(f) { return; }
        bare[b] = 1;
        let out: i64 = edges[if first { t } else { f }].to;
        if blocks[out].preds == 1 && blocks[out].term != TRAP { bare[out] = 2; }
        b = edges[if first { f } else { t }].to;
        if blocks[b].preds != 1 { return; }
    }
}
fn prologue(from: i64) {
    early = false; pushes = 0;
    for r in [3, 5, 12, 13, 14] { if ((used_regs >> r) & 1) != 0 { push_r(r); pushes += 1; } }
    frame = (out_words + all_slots()) * 8;
    // A library runs on a stack of its own, which has no guard. A signal or a
    // small function without calls fits into what is left of it.
    if library && (frame > 4096 || out_words > 0 || call_sum[call_sum.len - 1] > 0) {
        var r = RSP;
        if frame > 4096 { m_at(RSP, 0 - frame); rm(1, 0x8d, RAX); r = RAX; }
        m_at(ctx, FLOOR); rm(1, 0x3b, r);
        let ok = short(A); e(0x16cc, 2); land(ok);
    }
    else if frame > 4096 {
        // Touch every page, so that a deep stack can't jump over the guard.
        for i in frame / 4096 { m_at(RSP, 0 - (i + 1) * 4096); rm(0, 0x38 | BYTE, RAX); }
    }
    if frame > 0 { alu_ri(1, 5, RSP, frame); }
    for loc, i in param_loc {
        let v: i64 = seq[i];
        if uses[v] > 0 && last[v] >= from && home[v] >= 0 && home[v] != (loc as! i32) { moves.push(Move { to: home[v] as! u32, from: loc as! i32, value: 0, done: false }); }
    }
    do_moves();
    for i in param_loc.len {
        let v: i64 = seq[i];
        if uses[v] > 0 && last[v] >= from && saved[v] != 0 && home[v] < 32 { store_loc(SLOT + saved[v] - 1, home[v]); }
    }
}

var through: u32[>..] = [];
fn address_of(b: i64) -> i64 {
    var to = b;
    for _ in 4 { if through[to] == 0 { break; } to = through[to]; }
    return block_at[to];
}
fn emit_function() {
    jumps.clear(); tables.clear(); oob.clear(); thrown.clear(); pool.clear(); pool_uses.clear(); moves.clear();
    block_at.clear(); block_at.resize(blocks.len, 0); through.clear(); through.resize(blocks.len, 0);
    next_reload = 0;
    returned.clear(); returned.resize(blocks.len, 0);
    find_early();
    early = bare[0] != 0;
    if !early { prologue(0); }
    layout();
    for b, i in order {
        let next: i64 = if i + 1 < order.len { order[i + 1] } else { -1 };
        if is_ret(b) && returned[b] == blocks[b].preds { continue; }
        early = bare[b] != 0;
        if early { frame = 0; pushes = 0; } else { frame = (out_words + all_slots()) * 8; pushes = popcount((used_regs & CALLEE_SAVED) as! u64) as i64; }
        block_at[b] = at as! u32; fresh_at = -1; zero_at = -1;
        if blocks[b].preds != 1 { cmp_at = -1; checked_at = -1; }
        let first: i64 = block_seq[b];
        // Blocks move, and the list of reloads is in the order of the code.
        if reloads.len > 0 { find_reload(block_pos[b]); }
        find_copy(b);
        now = block_pos[b];
        for k in first..first + block_len[b] { emit_value(seq[k]); }
        now = block_end[b];
        copies_here();
        emit_end(b, next);
        // Nothing but a jump: others can go where it leads.
        if jumps.len > 0 && at == block_at[b] as i64 + 5 && jumps[jumps.len - 1].pos == block_at[b] + 1 { through[b] = jumps[jumps.len - 1].bb; }
    }
    if oob.len > 0 {
        for x in oob { patch32(x, at - x - 4); }
        e(0xf4, 1);
    }
    if thrown.len > 0 {
        for x in thrown { patch32(x, at - x - 4); }
        early = false; frame = (out_words + all_slots()) * 8;
        unwind();
    }
    for j in jumps { patch32(j.pos, address_of(j.bb) - j.pos - 4); }
    if pool.len > 0 {
        while (at & 7) != 0 { e(0xcc, 1); }
        let base = at;
        for x in pool { e(x, 8); }
        for x in pool_uses { patch32(x.pos, base + (x.entry as i64) * 8 - x.pos - 4 - x.behind); }
    }
    var i: i64 = 0;
    while i < tables.len {
        while (at & 3) != 0 { e(0xcc, 1); }
        let n = 0 - ((tables[i].bb as! i32) as i64);
        let base = at;
        patch32(tables[i].pos, base - tables[i].pos - 4);
        for k in n {
            let x = tables[i + 1 + k];
            let to: i64 = if x.pos != 0 { x.pos } else { address_of(x.bb) };
            e32(to - base);
        }
        i += n + 1;
    }
}
fn find_reload(pos: i64) {
    var lo: i64 = 0; var hi = reloads.len;
    while lo < hi { let m = (lo + hi) / 2; if reloads[m].at < pos { lo = m + 1; } else { hi = m; } }
    next_reload = lo;
}

// Copies from earlier blocks of the chain are still in their registers.
fn find_copy(b: i64) {
    let from = block_pos[chain[b]]; let pos = block_pos[b];
    var lo: i64 = 1; var hi = copies.len;
    while lo < hi { let m = (lo + hi) / 2; if copies[m].at < from { lo = m + 1; } else { hi = m; } }
    while lo < copies.len && copies[lo].at < pos { if copies[lo].until >= pos { copy_of[copies[lo].value] = lo as! u32; } lo += 1; }
    next_copy = lo;
}

fn compile_function(f: i64) {
    build(f);
    widen_loops();
    count_along();
    order_sums();
    join_choices();
    split_branches();
    number();
    lifetimes();
    allocate();
    emit_function();
}
