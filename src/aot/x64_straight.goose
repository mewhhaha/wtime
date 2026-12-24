namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_vreg;

// Registers for long runs of integer arithmetic, as in ciphers and hashes.
// The usual generator keeps a few locals in registers for a whole function and
// the rest on the stack. A run without memory access, branches or calls can
// use almost every register instead, and give each value one until its last
// use. When registers run out, the value that is needed last goes to the stack.
// Only the locals that code after the run may read are written back.

const STRAIGHT_IN: u8 = 0;    // a local before the run, or what a pinned register held
const STRAIGHT_CONST: u8 = 1; // imm
const STRAIGHT_ADD: u8 = 2;
const STRAIGHT_SUB: u8 = 3;
const STRAIGHT_MUL: u8 = 4;
const STRAIGHT_AND: u8 = 5;
const STRAIGHT_OR: u8 = 6;
const STRAIGHT_XOR: u8 = 7;
const STRAIGHT_ANDN: u8 = 8;  // ~a & b
const STRAIGHT_SHL: u8 = 9;   // a, imm
const STRAIGHT_SAR: u8 = 10;
const STRAIGHT_SHR: u8 = 11;
const STRAIGHT_ROR: u8 = 12;
const STRAIGHT_NOT: u8 = 13;  // a
const STRAIGHT_WRAP: u8 = 14;
const STRAIGHT_SEXT: u8 = 15;
const STRAIGHT_BSWAP: u8 = 16;
const STRAIGHT_STORE: u8 = 17; // write a to the slot at imm
const STRAIGHT_NEVER: i32 = 0x7FFFFFFF;
const STRAIGHT_MIN: i64 = 64; // instructions in a run
const STRAIGHT_REACH: i64 = 256;

// A 32-bit value always has a zero upper half.
struct StraightOp {
    imm: u64 = 0,
    a: i32 = -1,
    b: i32 = -1,
    next_a: i32 = STRAIGHT_NEVER, // when the operand is needed again
    next_b: i32 = STRAIGHT_NEVER,
    use_at: i32 = STRAIGHT_NEVER, // when this value is needed next
    slot: i32 = 0,                // where the stack holds it, or 0
    home: i32 = 0,                // slot of the local that receives it, or 0
    guest: i32 = -1,              // value that this slot held before the run
    reg: i8 = -1,
    op: u8 = 0,
    wide: bool = true,
}
struct StraightSet { local: u32 = 0, value: i32 = -1, ip: i64 = 0 }
struct StraightOut { reg: u8 = 0, value: i32 = -1 }

root struct Straight {
    runs: i64[>..] = [], // start, end
    run: i64 = 0,
    first: i64[>..] = [],
    last: i64[>..] = [],
    values: i32[>..] = [], // of the locals
    inputs: i32[>..] = [],
    marks: u8[>..] = [],
    touched: u32[>..] = [],
    sets: StraightSet[>..] = [],
    stack: i32[>..] = [],
    ops: StraightOp[>..] = [],
    consts: i32[>..] = [],
    outs: StraightOut[>..] = [],
    slots: i32[>..] = [],
    owner: i32[16] = [-1; 16],
    pinned: i32[16] = [-1; 16], // what each pinned register held before the run
    allowed: u32 = 0,
    failed: bool = false,
}

inline fn straight_supports(op: u16) -> bool {
    return op >= 0x20 && op <= 0x22 || op == 0x41 || op == 0x42 || op == 0x01
        || op >= 0x6A && op <= 0x6C || op >= 0x71 && op <= 0x78
        || op >= 0x7C && op <= 0x7E || op >= 0x83 && op <= 0x8A
        || op == 0xA7 || op == 0xAC || op == 0xAD;
}
inline fn straight_is_leave(code: const wdec::Instruction[:], ip: i64, end: i64) -> bool {
    return code[ip].opcode == 0x0C && code[ip].a == 0 && ip + 1 < end && code[ip + 1].opcode == 0x0B;
}
inline fn straight_is_block(ins: wdec::Instruction) -> bool {
    return ins.opcode == 0x02 && ins.imm_kind == wdec::IMM_BLOCK && (ins.u64_val as! i64) == -64;
}

// Find the runs of a body. A block belongs to a run if only its end leaves it.
fn straight_plan(s: Straight&, m: const wdec::Module&, start: i64, end: i64, locals: i64) {
    s.runs.clear();
    s.run = 0;
    let code = m.insns[..];
    var from = start;
    var blocks: i64[4] = [0; 4];
    var depth: i64 = 0;
    for ip in start..end {
        let op = code[ip].opcode;
        if straight_supports(op) || depth > 0 && straight_is_leave(code, ip, end) { continue; }
        if op == 0x0B && depth > 0 { depth -= 1; continue; }
        if depth < 4 && straight_is_block(code[ip]) { blocks[depth] = ip; depth += 1; continue; }
        // The run ends here, or before the first block that is still open.
        for k in 0..depth + 1 {
            let stop = if k < depth { blocks[k] } else { ip };
            if stop - from >= STRAIGHT_MIN { s.runs.push(from); s.runs.push(stop); }
            from = stop + 1;
        }
        depth = 0;
    }
    if s.runs.len == 0 { return; }
    s.first.clear(); s.first.resize(locals, -1);
    s.last.clear(); s.last.resize(locals, -1);
    s.values.clear(); s.values.resize(locals, -1);
    s.inputs.clear(); s.inputs.resize(locals, -1);
    s.marks.clear(); s.marks.resize(locals, 0);
    s.touched.clear();
    for ip in start..end {
        if code[ip].opcode < 0x20 || code[ip].opcode > 0x22 { continue; }
        let l = code[ip].a as i64;
        if s.first[l] < 0 { s.first[l] = ip; }
        s.last[l] = ip;
    }
}

// The start of the next run that ends well after ip.
fn straight_next(s: Straight&, ip: i64) -> i64 {
    while s.run < s.runs.len && s.runs[s.run + 1] - ip < STRAIGHT_MIN { s.run += 2; }
    return if s.run < s.runs.len { s.runs[s.run] } else { 0x7FFFFFFFFFFFFFFF };
}

fn straight_const(s: Straight&, imm: u64) -> i32 {
    for c in s.consts { if s.ops[c].imm == imm { return c; } }
    s.ops.push(StraightOp { imm: imm, op: STRAIGHT_CONST, wide: imm > 0xFFFFFFFF, .. });
    let v = (s.ops.len - 1) as! i32;
    if s.consts.len < 32 { s.consts.push(v); }
    return v;
}
fn straight_push(s: Straight&, op: u8, wide: bool, a: i32, b: i32, imm: u64 = 0) -> i32 {
    s.ops.push(StraightOp { imm: imm, a: a, b: b, op: op, wide: wide, .. });
    return (s.ops.len - 1) as! i32;
}
inline fn straight_is(s: const Straight&, v: i32, op: u8, imm: u64) -> bool {
    return s.ops[v].op == op && s.ops[v].imm == imm;
}
// v is x & mask: returns x, or -1.
fn straight_masked(s: const Straight&, v: i32, mask: u64) -> i32 {
    let x = s.ops[v];
    if x.op != STRAIGHT_AND { return -1; }
    if straight_is(s, x.b, STRAIGHT_CONST, mask) { return x.a; }
    if straight_is(s, x.a, STRAIGHT_CONST, mask) { return x.b; }
    return -1;
}
// v exchanges neighbouring groups of `by` bits in x: returns x, or -1.
fn straight_exchanged(s: const Straight&, v: i32, by: u64, mask: u64) -> i32 {
    let x = s.ops[v];
    if x.op != STRAIGHT_OR { return -1; }
    for turn in 0..2 {
        let up = if turn == 0 { x.a } else { x.b };
        let down = if turn == 0 { x.b } else { x.a };
        if !straight_is(s, up, STRAIGHT_SHL, by) { continue; }
        let from = straight_masked(s, s.ops[up].a, mask);
        if from < 0 { continue; }
        let shifted = straight_masked(s, down, mask);
        if shifted >= 0 && straight_is(s, shifted, STRAIGHT_SHR, by) && s.ops[shifted].a == from { return from; }
    }
    return -1;
}
fn straight_binary(s: Straight&, op: u8, wide: bool, a: i32, b: i32) -> i32 {
    let ones: u64 = if wide { 0xFFFFFFFFFFFFFFFF } else { 0xFFFFFFFF };
    if op == STRAIGHT_XOR {
        if straight_is(s, b, STRAIGHT_CONST, ones) { return straight_push(s, STRAIGHT_NOT, wide, a, -1); }
        if straight_is(s, a, STRAIGHT_CONST, ones) { return straight_push(s, STRAIGHT_NOT, wide, b, -1); }
    }
    if op == STRAIGHT_AND {
        if s.ops[a].op == STRAIGHT_NOT && s.ops[a].wide == wide && s.ops[b].op != STRAIGHT_CONST { return straight_push(s, STRAIGHT_ANDN, wide, s.ops[a].a, b); }
        if s.ops[b].op == STRAIGHT_NOT && s.ops[b].wide == wide && s.ops[a].op != STRAIGHT_CONST { return straight_push(s, STRAIGHT_ANDN, wide, s.ops[b].a, a); }
    }
    if op == STRAIGHT_OR {
        let x = s.ops[a];
        let y = s.ops[b];
        let bits: u64 = if wide { 64 } else { 32 };
        if x.op == STRAIGHT_SHL && y.op == STRAIGHT_SHR && x.a == y.a && x.imm + y.imm == bits && x.wide == wide && y.wide == wide {
            return straight_push(s, STRAIGHT_ROR, wide, x.a, -1, y.imm);
        }
        if x.op == STRAIGHT_SHR && y.op == STRAIGHT_SHL && x.a == y.a && x.imm + y.imm == bits && x.wide == wide && y.wide == wide {
            return straight_push(s, STRAIGHT_ROR, wide, x.a, -1, x.imm);
        }
        if !wide && x.op == STRAIGHT_ROR && y.op == STRAIGHT_ROR && !x.wide && !y.wide && x.imm + y.imm == 32 && (x.imm == 8 || x.imm == 24) {
            let even = straight_masked(s, if x.imm == 8 { x.a } else { y.a }, 0x00FF00FF);
            let odd = straight_masked(s, if x.imm == 8 { y.a } else { x.a }, 0xFF00FF00);
            if even >= 0 && even == odd { return straight_push(s, STRAIGHT_BSWAP, false, even, -1); }
        }
    }
    return straight_push(s, op, wide, a, b);
}
fn straight_shift(s: Straight&, op: u8, wide: bool, a: i32, count: u64) -> i32 {
    if count == 0 { return a; }
    if op == STRAIGHT_ROR && wide && count == 32 {
        let pairs = straight_exchanged(s, a, 16, 0x0000FFFF0000FFFF);
        if pairs >= 0 {
            let from = straight_exchanged(s, pairs, 8, 0x00FF00FF00FF00FF);
            if from >= 0 { return straight_push(s, STRAIGHT_BSWAP, true, from, -1); }
        }
    }
    return straight_push(s, op, wide, a, -1, count);
}

// The value of a local that the run reads before writing it.
fn straight_input(s: Straight&, vs: const X64VState&, offsets: const i32[:], l: u32) -> i32 {
    let narrow = vs.local_is_32[l];
    if vs.local_is_const.len > (l as i64) && vs.local_is_const[l] {
        let imm = vs.local_const_val[l];
        return straight_const(s, if narrow { imm & 0xFFFFFFFF } else { imm });
    }
    let r = vs.local_reg[l];
    if r < 0 {
        let v = straight_push(s, STRAIGHT_IN, !narrow, -1, -1);
        s.ops[v].slot = vs_ldisp(vs, offsets, l);
        s.inputs[l] = v;
        return v;
    }
    let v = s.pinned[r];
    if narrow && s.ops[v].wide { return straight_push(s, STRAIGHT_WRAP, false, v, -1); }
    return v;
}

// Turn the instructions from ip into values. Returns the end of the last
// complete statement.
fn straight_read(s: Straight&, vs: const X64VState&, m: const wdec::Module&, bi: i64, ip: i64, end: i64, offsets: const i32[:]) -> i64 {
    s.ops.clear(); s.consts.clear(); s.stack.clear(); s.sets.clear(); s.outs.clear(); s.slots.clear();
    for l in s.touched { s.values[l] = -1; s.inputs[l] = -1; s.marks[l] = 0; }
    s.touched.clear();
    for r in 0..16 {
        s.owner[r] = -1;
        s.pinned[r] = -1;
        if (vs.pinned_mask & vs_reg_bit(r as! u8)) == 0 { continue; }
        s.pinned[r] = straight_push(s, STRAIGHT_IN, !vs.reg_is_i32[r], -1, -1);
        s.ops[s.pinned[r]].reg = r as! i8;
    }
    let ty = m.subtypes[m.functions[bi]];
    let first_local = m.bodies[bi].locals_start;
    let code = m.insns[..];
    var done = ip;
    var heights: i64[4] = [0; 4];
    var depth: i64 = 0;
    for at in ip..end {
        let ins = code[at];
        let op = ins.opcode;
        let live = vs_insn_live(vs, at);
        if (live & (IL_BLOCK_RES | IL_NOOP_GLOBAL)) != 0 { break; }
        if op == 0x20 || op == 0x21 || op == 0x22 {
            let l = ins.a;
            let kind = if (l as i64) < ty.len1 { m.val_types[ty.start1 + l].kind } else { m.local_types[first_local + l - ty.len1].kind };
            if kind != wtype::ValKind.I32 && kind != wtype::ValKind.I64 { break; }
            if s.values[l] < 0 {
                s.touched.push(l);
                // Read before written: in a loop the run may see its own last value.
                if op == 0x20 { s.values[l] = straight_input(s, vs, offsets, l); s.marks[l] = 16; }
            }
            if op == 0x20 { s.stack.push(s.values[l]); }
            else {
                if s.stack.len == 0 { break; }
                s.values[l] = s.stack[s.stack.len - 1];
                s.sets.push(StraightSet { local: l, value: s.values[l], ip: at });
                if op == 0x21 { let _ = s.stack.pop(); }
            }
        } else if op == 0x41 { s.stack.push(straight_const(s, ins.a as u64)); }
        else if op == 0x42 { s.stack.push(straight_const(s, ins.u64_val)); }
        else if op == 0x01 { }
        else if op == 0x02 {
            if !straight_is_block(ins) || depth == 4 { break; }
            heights[depth] = s.stack.len;
            depth += 1;
            continue;
        } else if op == 0x0C {
            if depth == 0 || !straight_is_leave(code, at, end) || s.stack.len != heights[depth - 1] { break; }
            continue;
        } else if op == 0x0B {
            if depth == 0 { break; }
            depth -= 1;
        } else if op == 0xA7 || op == 0xAC || op == 0xAD {
            if s.stack.len < 1 { break; }
            let v = s.stack.pop();
            if op == 0xAC { s.stack.push(straight_push(s, STRAIGHT_SEXT, true, v, -1)); }
            else if op == 0xAD || !s.ops[v].wide { s.stack.push(v); }
            else if s.ops[v].op == STRAIGHT_CONST { s.stack.push(straight_const(s, s.ops[v].imm & 0xFFFFFFFF)); }
            else { s.stack.push(straight_push(s, STRAIGHT_WRAP, false, v, -1)); }
        } else {
            if !straight_supports(op) || s.stack.len < 2 { break; }
            let wide = op >= 0x7C;
            let k = if wide { op } else { op + 0x12 };
            let y = s.stack[s.stack.len - 1];
            let x = s.stack[s.stack.len - 2];
            if k >= 0x86 && s.ops[y].op != STRAIGHT_CONST { break; }
            s.stack.resize(s.stack.len - 2, -1);
            let bits: u64 = if wide { 64 } else { 32 };
            let count = s.ops[y].imm & (bits - 1);
            s.stack.push(match k {
                0x7C => { straight_binary(s, STRAIGHT_ADD, wide, x, y) }, 0x7D => { straight_binary(s, STRAIGHT_SUB, wide, x, y) },
                0x7E => { straight_binary(s, STRAIGHT_MUL, wide, x, y) }, 0x83 => { straight_binary(s, STRAIGHT_AND, wide, x, y) },
                0x84 => { straight_binary(s, STRAIGHT_OR, wide, x, y) }, 0x85 => { straight_binary(s, STRAIGHT_XOR, wide, x, y) },
                0x86 => { straight_shift(s, STRAIGHT_SHL, wide, x, count) }, 0x87 => { straight_shift(s, STRAIGHT_SAR, wide, x, count) },
                0x88 => { straight_shift(s, STRAIGHT_SHR, wide, x, count) }, 0x89 => { straight_shift(s, STRAIGHT_ROR, wide, x, (bits - count) & (bits - 1)) },
                _ => { straight_shift(s, STRAIGHT_ROR, wide, x, count) },
            });
        }
        if s.stack.len == 0 && depth == 0 { done = at + 1; }
    }
    return done;
}

// Find which written locals the code after the run may read.
fn straight_marks(s: Straight&, m: const wdec::Module&, done: i64, end: i64) {
    let code = m.insns[..];
    var rest: u8 = 1;
    for ip in done..end {
        let op = code[ip].opcode;
        if op == 0x0F || op == 0x00 || ip == end - 1 { rest = 2; break; }
        if op >= 0x20 && op <= 0x22 {
            let l = code[ip].a;
            if (s.marks[l] & 3) == 0 { if s.marks[l] == 0 { s.touched.push(l); } s.marks[l] |= if op == 0x20 { 1 } else { 2 }; }
        }
        if op >= 0x03 && op <= 0x0A || op >= 0x0C && op <= 0x0E || op == 0x12 || op == 0x13 || op == 0x15 || op == 0x1F || op >= 0xD0 && op < 0xFC00 || ip - done > STRAIGHT_REACH { break; }
    }
    for k in 0..s.touched.len {
        let l = s.touched[k];
        if (s.marks[l] & 3) == 0 { s.marks[l] |= rest; }
    }
}

// Whether only the run uses the local, and writes it before reading it.
inline fn straight_inside(s: const Straight&, l: u32, start: i64, done: i64) -> bool {
    return s.first[l] >= start && s.last[l] < done && (s.marks[l] & 16) == 0;
}

// Choose the slots, registers and values that the run leaves behind.
fn straight_results(s: Straight&, vs: const X64VState&, m: const wdec::Module&, bi: i64, start: i64, done: i64, end: i64, offsets: const i32[:]) {
    straight_marks(s, m, done, end);
    while s.sets.len > 0 && s.sets[s.sets.len - 1].ip >= done { let _ = s.sets.pop(); }
    var keep: i32[16] = [-1; 16];
    for k in 0..s.first.len {
        let l = k as! u32;
        let r = vs.local_reg[l];
        if r >= 0 && !straight_inside(s, l, start, done) { keep[r] = s.pinned[r]; }
    }
    // The last write of each local counts.
    var k = s.sets.len;
    while k > 0 {
        k -= 1;
        let set = s.sets[k];
        let l = set.local;
        if (s.marks[l] & 4) != 0 { continue; }
        let mark = s.marks[l];
        s.marks[l] = mark | 4;
        let inside = straight_inside(s, l, start, done);
        let dead = inside || (mark & 3) == 2 || (vs_insn_live(vs, set.ip) & IL_DEAD_DEF) != 0;
        let r = vs.local_reg[l];
        let home = vs_ldisp(vs, offsets, l);
        if !dead {
            if r < 0 {
                let store = straight_push(s, STRAIGHT_STORE, true, set.value, -1);
                s.ops[store].slot = home;
                s.ops[store].guest = s.inputs[l];
                if s.ops[set.value].home == 0 { s.ops[set.value].home = home; s.ops[set.value].guest = s.inputs[l]; }
            } else if (s.marks[l] & 8) == 0 {
                keep[r] = set.value;
                // Locals that share the register were written earlier.
                for k in 0..s.first.len { let o = k as! u32; if vs.local_reg[o] == r { if s.marks[o] == 0 { s.touched.push(o); } s.marks[o] |= 8; } }
            }
        } else if inside && s.inputs[l] < 0 && (l as i64) >= m.subtypes[m.functions[bi]].len1 { s.slots.push(home); }
    }
    for r in 0..16 { if keep[r] >= 0 { s.outs.push(StraightOut { reg: r as! u8, value: keep[r] }); } }
}

// Link the uses of each value and return how many are live at once.
fn straight_uses(s: Straight&) -> i64 {
    let last = s.ops.len as! i32;
    var live: i64 = 0;
    for out in s.outs {
        if s.ops[out.value].use_at == STRAIGHT_NEVER && s.ops[out.value].op != STRAIGHT_CONST { live += 1; }
        s.ops[out.value].use_at = last;
    }
    var most = live;
    var i = s.ops.len;
    while i > 0 {
        i -= 1;
        let op = s.ops[i];
        if op.op != STRAIGHT_STORE && op.use_at == STRAIGHT_NEVER { continue; }
        if op.op != STRAIGHT_STORE && op.op != STRAIGHT_CONST { live -= 1; }
        if op.b >= 0 {
            let next = s.ops[op.b].use_at;
            if next == STRAIGHT_NEVER && s.ops[op.b].op != STRAIGHT_CONST { live += 1; }
            s.ops[i].next_b = next;
            s.ops[op.b].use_at = i as! i32;
        }
        if op.a >= 0 {
            let next = s.ops[op.a].use_at;
            if next == STRAIGHT_NEVER && s.ops[op.a].op != STRAIGHT_CONST { live += 1; }
            s.ops[i].next_a = next;
            s.ops[op.a].use_at = i as! i32;
        }
        most = max(most, live);
    }
    return most;
}

fn straight_take_slot(s: Straight&) -> i32 {
    if s.slots.len == 0 { s.failed = true; return 8; }
    return s.slots.pop();
}
// Whether the slot of a local still holds a value from before the run.
inline fn straight_waits(s: const Straight&, guest: i32, slot: i32) -> bool {
    return guest >= 0 && s.ops[guest].slot == slot && s.ops[guest].use_at != STRAIGHT_NEVER;
}
fn straight_free(s: Straight&, avoid: u32) -> i32 {
    for r in 0..16 {
        if (s.allowed & ~avoid & ((1 as u32) << (r as u32))) != 0 && s.owner[r] < 0 { return r as! i32; }
    }
    return -1;
}
// Get a register, moving the value that is needed last to the stack.
fn straight_register(a: X64Asm&, s: Straight&, avoid: u32) -> u8 {
    let free = straight_free(s, avoid);
    if free >= 0 { return free as! u8; }
    var best: i64 = -1;
    var clean: i64 = -1;
    for r in 0..16 {
        if (s.allowed & ~avoid & ((1 as u32) << (r as u32))) == 0 { continue; }
        let v = s.ops[s.owner[r]];
        if best < 0 || v.use_at > s.ops[s.owner[best]].use_at { best = r; }
        if (v.op == STRAIGHT_CONST || v.slot != 0) && (clean < 0 || v.use_at > s.ops[s.owner[clean]].use_at) { clean = r; }
    }
    if best < 0 { s.failed = true; return RAX; }
    if clean >= 0 && s.ops[s.owner[best]].use_at - s.ops[s.owner[clean]].use_at < 8 { best = clean; }
    let v = s.owner[best];
    let x = s.ops[v];
    if x.op != STRAIGHT_CONST && x.slot == 0 {
        let slot = if x.home != 0 && !straight_waits(s, x.guest, x.home) { x.home } else { straight_take_slot(s) };
        x64_mov_mr(a, true, RBP, slot, best as! u8);
        s.ops[v].slot = slot;
    }
    s.ops[v].reg = -1;
    s.owner[best] = -1;
    return best as! u8;
}
fn straight_load(a: X64Asm&, s: const Straight&, v: i32, r: u8) {
    let x = s.ops[v];
    if x.reg >= 0 { x64_mov_rr(a, true, r, x.reg as! u8); }
    else if x.op == STRAIGHT_CONST { x64_mov_ri_opt(a, true, r, x.imm); }
    else { x64_mov_rm(a, x.wide, r, RBP, x.slot); }
}
fn straight_own(s: Straight&, v: i32, r: u8) {
    s.ops[v].reg = r as! i8;
    s.owner[r] = v;
}
fn straight_in_register(a: X64Asm&, s: Straight&, v: i32, avoid: u32) -> u8 {
    if s.ops[v].reg >= 0 { return s.ops[v].reg as! u8; }
    let r = straight_register(a, s, avoid);
    straight_load(a, s, v, r);
    straight_own(s, v, r);
    return r;
}
// Note a use. The last one gives back the register and the slot.
fn straight_used(s: Straight&, v: i32, next: i32) {
    s.ops[v].use_at = next;
    if next != STRAIGHT_NEVER { return; }
    let x = s.ops[v];
    if x.reg >= 0 { s.owner[x.reg] = -1; s.ops[v].reg = -1; }
    if x.slot != 0 && x.op != STRAIGHT_IN && x.slot != x.home { s.slots.push(x.slot); }
}
inline fn straight_bit(s: const Straight&, v: i32) -> u32 {
    if v < 0 || s.ops[v].reg < 0 { return 0; }
    return (1 as u32) << (s.ops[v].reg as! u32);
}
fn straight_fits(imm: u64, wide: bool) -> bool { return !wide || vs_fits_i32(imm); }

const STRAIGHT_FORMS: u8[8] = [0, 0, 0x01, 0x29, 0, 0x21, 0x09, 0x31];
const STRAIGHT_SUBS: u8[8] = [0, 0, 0, 5, 0, 4, 1, 6];

fn straight_emit_binary(a: X64Asm&, s: Straight&, i: i64) {
    let op = s.ops[i];
    var x = op.a;
    var y = op.b;
    var next_x = op.next_a;
    var next_y = op.next_b;
    if x == y { next_x = next_y; }
    let x_ends = s.ops[x].reg >= 0 && next_x == STRAIGHT_NEVER;
    let y_ends = s.ops[y].reg >= 0 && next_y == STRAIGHT_NEVER;
    if op.op != STRAIGHT_SUB && x != y && s.ops[y].op != STRAIGHT_CONST
        && (s.ops[x].op == STRAIGHT_CONST || y_ends && !x_ends || s.ops[x].reg < 0 && s.ops[y].reg >= 0) {
        let v = x; x = y; y = v;
        let n = next_x; next_x = next_y; next_y = n;
    }
    // An `and` with a positive 32-bit constant clears the upper half anyway.
    var wide = op.wide;
    var imm: u64 = 0;
    var is_imm = false;
    if s.ops[y].op == STRAIGHT_CONST {
        imm = s.ops[y].imm;
        if op.op == STRAIGHT_AND && imm <= 0xFFFFFFFF { wide = false; }
        is_imm = straight_fits(imm, wide);
    }
    if !is_imm && s.ops[y].reg < 0 {
        let z = s.ops[y];
        // The upper half of a stored 32-bit local is not known.
        let load = z.op == STRAIGHT_IN && !z.wide && wide || z.op == STRAIGHT_CONST && op.op == STRAIGHT_MUL
            || next_y - i < 32 && straight_free(s, straight_bit(s, x)) >= 0;
        if load { let _ = straight_in_register(a, s, y, straight_bit(s, x)); }
    }
    let held = straight_bit(s, x) | straight_bit(s, y);
    let rx = s.ops[x].reg;
    let ry = s.ops[y].reg;
    var dst: u8 = 0;
    var done = false;
    if rx >= 0 && next_x == STRAIGHT_NEVER && x != y {
        dst = rx as! u8;
    } else {
        // The sum of two values can take the register of either.
        if op.op == STRAIGHT_ADD && rx >= 0 && !is_imm && ry >= 0 && x != y && next_y == STRAIGHT_NEVER { dst = ry as! u8; }
        else { dst = straight_register(a, s, held); }
        if rx >= 0 && (op.op == STRAIGHT_ADD || op.op == STRAIGHT_SUB) && is_imm {
            let by = if op.op == STRAIGHT_ADD { imm as! i32 } else { (0 - ((imm as! i32) as i64)) as! i32 };
            if (imm as! i32) as i64 != -2147483648 { x64_lea_disp_w(a, wide, dst, rx as! u8, by); done = true; }
        } else if rx >= 0 && op.op == STRAIGHT_ADD && ry >= 0 {
            x64_lea_sib_w(a, wide, dst, rx as! u8, ry as! u8);
            done = true;
        } else if rx >= 0 && op.op == STRAIGHT_MUL && is_imm {
            x64_imul_rri(a, wide, dst, rx as! u8, imm as! i32);
            done = true;
        }
        if !done { straight_load(a, s, x, dst); }
    }
    if !done {
        if is_imm {
            if op.op == STRAIGHT_MUL { x64_imul_rri(a, wide, dst, dst, imm as! i32); }
            else { x64_alu_ri(a, wide, STRAIGHT_SUBS[op.op], dst, imm as! i32); }
        } else if ry >= 0 {
            if op.op == STRAIGHT_MUL { x64_imul_rr(a, wide, dst, ry as! u8); }
            else { x64_alu_rr(a, wide, STRAIGHT_FORMS[op.op], dst, ry as! u8); }
        } else if s.ops[y].op == STRAIGHT_CONST {
            x64_alu_rip(a, wide, STRAIGHT_FORMS[op.op] + 2, dst, x64_add_u64_rodata(a, s.ops[y].imm));
        } else if op.op == STRAIGHT_MUL {
            x64_rex(a, wide, dst, 0, RBP);
            a.code.push(0x0F); a.code.push(0xAF);
            x64_modrm_disp(a, dst, RBP, s.ops[y].slot);
        } else {
            x64_alu_rm(a, wide, STRAIGHT_FORMS[op.op] + 2, dst, RBP, s.ops[y].slot);
        }
    }
    straight_used(s, x, next_x);
    if x != y { straight_used(s, y, next_y); }
    straight_own(s, i as! i32, dst);
}

fn straight_emit_unary(a: X64Asm&, s: Straight&, i: i64) {
    let op = s.ops[i];
    let x = op.a;
    let rx = s.ops[x].reg;
    let own = rx >= 0 && op.next_a == STRAIGHT_NEVER;
    let dst = if own { rx as! u8 } else { straight_register(a, s, straight_bit(s, x)) };
    let count = op.imm as! u8;
    if op.op == STRAIGHT_WRAP {
        if rx >= 0 { x64_mov_rr(a, false, dst, rx as! u8); }
        else { x64_mov_rm(a, false, dst, RBP, s.ops[x].slot); }
    } else if op.op == STRAIGHT_SEXT {
        if rx < 0 { straight_load(a, s, x, dst); }
        x64_rex(a, true, dst, 0, if rx >= 0 { rx as! u8 } else { dst });
        a.code.push(0x63);
        x64_modrm_reg(a, dst, if rx >= 0 { rx as! u8 } else { dst });
    } else if op.op == STRAIGHT_ROR && rx >= 0 && !own && a.isa >= 3 {
        x64_vex_rrr(a, 3, 3, op.wide, 0xF0, dst, 0, rx as! u8);
        a.code.push(count);
    } else {
        if !own { straight_load(a, s, x, dst); }
        match op.op {
            STRAIGHT_SHL => { x64_shift_imm(a, op.wide, 4, dst, count); },
            STRAIGHT_SAR => { x64_shift_imm(a, op.wide, 7, dst, count); },
            STRAIGHT_SHR => { x64_shift_imm(a, op.wide, 5, dst, count); },
            STRAIGHT_ROR => { x64_shift_imm(a, op.wide, 1, dst, count); },
            STRAIGHT_NOT => { x64_rex(a, op.wide, 0, 0, dst); a.code.push(0xF7); x64_modrm_reg(a, 2, dst); },
            _ => { x64_rex(a, op.wide, 0, 0, dst); a.code.push(0x0F); a.code.push(0xC8 | (dst & 7)); },
        }
    }
    straight_used(s, x, op.next_a);
    straight_own(s, i as! i32, dst);
}

fn straight_emit_andn(a: X64Asm&, s: Straight&, i: i64) {
    let op = s.ops[i];
    let next_a = if op.a == op.b { op.next_b } else { op.next_a };
    let ra = straight_in_register(a, s, op.a, straight_bit(s, op.b));
    let rb = straight_in_register(a, s, op.b, straight_bit(s, op.a));
    let dst = if next_a == STRAIGHT_NEVER { ra } else if op.next_b == STRAIGHT_NEVER { rb }
        else { straight_register(a, s, straight_bit(s, op.a) | straight_bit(s, op.b)) };
    if a.isa >= 3 { x64_vex_rrr(a, 2, 0, op.wide, 0xF2, dst, ra, rb); }
    else if dst == rb && ra != rb {
        // b & ~a is a ^ (a | b).
        x64_or_rr(a, op.wide, dst, ra);
        x64_xor_rr(a, op.wide, dst, ra);
    } else {
        x64_mov_rr(a, true, dst, ra);
        x64_rex(a, op.wide, 0, 0, dst); a.code.push(0xF7); x64_modrm_reg(a, 2, dst);
        if ra != rb { x64_and_rr(a, op.wide, dst, rb); } else { x64_xor_rr(a, false, dst, dst); }
    }
    straight_used(s, op.a, next_a);
    if op.b != op.a { straight_used(s, op.b, op.next_b); }
    straight_own(s, i as! i32, dst);
}

fn straight_emit_store(a: X64Asm&, s: Straight&, i: i64) {
    let op = s.ops[i];
    // Something later may still need what the slot held before the run.
    if straight_waits(s, op.guest, op.slot) && !(op.guest == op.a && op.next_a == STRAIGHT_NEVER) {
        let _ = straight_in_register(a, s, op.guest, straight_bit(s, op.a));
        s.ops[op.guest].slot = 0;
    }
    let x = s.ops[op.a];
    if x.slot != op.slot || x.op == STRAIGHT_IN && !x.wide {
        if x.reg < 0 && x.op == STRAIGHT_CONST && vs_fits_i32(x.imm) { x64_mov_mi32(a, true, RBP, op.slot, x.imm as! i32); }
        else { x64_mov_mr(a, true, RBP, op.slot, straight_in_register(a, s, op.a, 0)); }
    }
    straight_used(s, op.a, op.next_a);
}

// Move the results to the registers of their locals.
fn straight_finish(a: X64Asm&, s: Straight&) {
    var left = s.outs.len;
    while left > 0 {
        left = 0;
        var moved = false;
        for k in 0..s.outs.len {
            let out = s.outs[k];
            if out.value < 0 { continue; }
            let from = s.ops[out.value].reg;
            if from < 0 { continue; }
            if from == (out.reg as i8) { continue; }
            left += 1;
            var busy = false;
            for o in s.outs { if o.value >= 0 && o.reg != out.reg && s.ops[o.value].reg == (out.reg as i8) { busy = true; } }
            if busy { continue; }
            x64_mov_rr(a, true, out.reg, from as! u8);
            s.outs[k].value = -1;
            moved = true;
        }
        if left > 0 && !moved {
            // Only cycles are left. One exchange completes one move.
            for k in 0..s.outs.len {
                let out = s.outs[k];
                if out.value < 0 || s.ops[out.value].reg < 0 || s.ops[out.value].reg == (out.reg as i8) { continue; }
                let from = s.ops[out.value].reg;
                x64_xchg_rr(a, out.reg, from as! u8);
                let other = s.owner[out.reg];
                if other >= 0 { s.ops[other].reg = from; }
                s.owner[from] = other;
                straight_own(s, out.value, out.reg);
                break;
            }
        }
    }
    for out in s.outs {
        if out.value >= 0 && s.ops[out.value].reg < 0 { straight_load(a, s, out.value, out.reg); }
    }
}

// Compile the run at ip if that pays. Returns the next instruction.
fn x64_straight(a: X64Asm&, vs: X64VState&, s: Straight&, m: const wdec::Module&, bi: i64, ip: i64, end: i64, offsets: const i32[:]) -> i64 {
    let done = straight_read(s, vs, m, bi, ip, end, offsets);
    if done - ip < STRAIGHT_MIN { return ip; }
    let body = m.bodies[bi];
    straight_results(s, vs, m, bi, ip, done, body.insns_start + body.insns_len, offsets);
    let most = straight_uses(s);
    var usable: u32 = 0;
    for r in VS_SCRATCH_REGS { usable |= vs_reg_bit(r); }
    for r in vs.saved_regs { usable |= vs_reg_bit(r); }
    usable |= vs.pinned_mask;
    var count: i64 = 0;
    for r in 0..16 { if (usable & vs_reg_bit(r as! u8)) != 0 { count += 1; } }
    // Borrow registers that hold the memory, the globals or a caller's value.
    var borrowed: u8[>..] = [];
    var want = most + 2 - count;
    for r in [RSI, R8, R9, R10, RBX, R14, R13, R12, R15] {
        if want <= 0 || borrowed.len >= s.slots.len { break; }
        if (usable & vs_reg_bit(r)) != 0 { continue; }
        borrowed.push(r);
        usable |= vs_reg_bit(r);
        want -= 1;
    }
    vs_flush(a, vs, offsets);
    vs_gpcache_clear(vs);
    let code_at = a.code.len;
    let fixups_at = a.fixups.len;
    s.allowed = usable;
    s.failed = false;
    var kept: i32[16] = [0; 16];
    for r in borrowed {
        kept[r] = straight_take_slot(s);
        x64_mov_mr(a, true, RBP, kept[r], r);
    }
    for r in 0..16 { if s.pinned[r] >= 0 && s.ops[s.pinned[r]].use_at != STRAIGHT_NEVER { s.owner[r] = s.pinned[r]; } }
    for i in 0..s.ops.len {
        let op = s.ops[i];
        if op.op == STRAIGHT_STORE { straight_emit_store(a, s, i); }
        else if op.op <= STRAIGHT_CONST || op.use_at == STRAIGHT_NEVER { continue; }
        else if op.op < STRAIGHT_ANDN { straight_emit_binary(a, s, i); }
        else if op.op == STRAIGHT_ANDN { straight_emit_andn(a, s, i); }
        else { straight_emit_unary(a, s, i); }
        if s.failed { break; }
    }
    if s.failed {
        a.code.resize(code_at, 0);
        a.fixups.resize(fixups_at, X64Fixup { pos: 0, label: 0, kind: 0 });
        return ip;
    }
    straight_finish(a, s);
    
    for r in borrowed { x64_mov_rm(a, true, r, RBP, kept[r]); }
    for set in s.sets { vs_bound_kill(vs, set.local); }
    // Later peepholes must not take back or merge with what the run emitted.
    a.vec.end = -1;
    a.last_push_end = -1;
    return done;
}
