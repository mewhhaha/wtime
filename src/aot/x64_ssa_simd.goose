namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_float;
import aot.x64_simd;
import aot.x64_ssa;
import aot.x64_ssa_alloc;
import aot.x64_ssa_emit;

// Selections, floating point and vectors for x64_ssa.goose. Vector operations
// without a short sequence here go through the stack version in x64_simd.goose.

const SV_NONE: u8 = 0;
const SV_UNARY: u8 = 1;    // vector to vector
const SV_BINARY: u8 = 2;
const SV_TERNARY: u8 = 3;
const SV_SHIFT: u8 = 4;    // vector and count
const SV_SPLAT: u8 = 5;
const SV_EXTRACT: u8 = 6;
const SV_REPLACE: u8 = 7;
const SV_TEST: u8 = 8;     // vector to 0 or 1
const SV_MASK: u8 = 9;     // vector to one bit for each lane

// ---- Values ----

fn ssa_simd_kind(op: u16) -> u8 {
    let sub = op - 0xFD00;
    if sub == 13 || sub == 14 { return SV_BINARY; }
    if sub >= 15 && sub <= 20 { return SV_SPLAT; }
    if sub >= 21 && sub <= 34 {
        return if sub == 23 || sub == 26 || sub == 28 || sub == 30 || sub == 32 || sub == 34 { SV_REPLACE } else { SV_EXTRACT };
    }
    if sub >= 35 && sub <= 76 || sub >= 78 && sub <= 81 { return SV_BINARY; }
    if sub == 77 || sub == 94 || sub == 95 { return SV_UNARY; }
    if sub == 82 { return SV_TERNARY; }
    if sub == 83 { return SV_TEST; }
    if sub >= 96 && sub <= 223 {
        if sub >= 103 && sub <= 106 || sub == 116 || sub == 117 || sub == 122 || sub == 148 { return SV_UNARY; }
        if sub >= 124 && sub <= 127 { return SV_UNARY; }
        let k = sub % 32;
        if k <= 1 || sub == 98 { return SV_UNARY; }
        if k == 3 { return SV_TEST; }
        if k == 4 { return SV_MASK; }
        if k >= 7 && k <= 10 { return SV_UNARY; }
        if k >= 11 && k <= 13 { return SV_SHIFT; }
        if x64_vec_binary(sub) != 0 || x64_vec_sse38_binary(sub) != 0 || sub == 130 || sub >= 213 && sub <= 219 { return SV_BINARY; }
        if k >= 28 && sub >= 156 { return SV_BINARY; }
        return SV_NONE;
    }
    if sub >= 248 { return SV_UNARY; }
    if sub >= 224 {
        let k = (sub - 224) % 12;
        if k <= 1 || k == 3 { return SV_UNARY; }
        if k == 2 { return SV_NONE; }
        return SV_BINARY;
    }
    return SV_NONE;
}

fn ssa_simd_effect(ins: const wdec::Instruction&) -> i64, i64 {
    let op = ins.opcode;
    if op == 0xFD0C { return 0, 1; }
    if ssa_loads(op) || ssa_stores(op) || ssa_lane_loads(op) {
        if ins.b != 0 { return -1, 0; }
        if ssa_loads(op) { return 1, 1; }
        return 2, if ssa_stores(op) { 0 } else { 1 };
    }
    let k = ssa_simd_kind(op);
    if k == SV_NONE { return -1, 0; }
    if k == SV_TERNARY { return 3, 1; }
    if k == SV_BINARY || k == SV_SHIFT || k == SV_REPLACE { return 2, 1; }
    return 1, 1;
}

fn ssa_simd_value(s: Ssa&, ins: const wdec::Instruction&) {
    let op = ins.opcode;
    let sub = op - 0xFD00;
    let k = ssa_simd_kind(op);
    if k == SV_TERNARY {
        let z = ssa_pop(s);
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        if x == y { s.stack.push(x); return; }
        if x == z || y == z { s.stack.push(ssa_pure(s, if x == z { 0xFD50 } else { 0xFD4E }, ST_V128, false, x, y, 0)); return; }
        s.stack.push(ssa_pure(s, op, ST_V128, false, x, y, 0, 0, z));
        return;
    }
    if k == SV_BINARY || k == SV_SHIFT || k == SV_REPLACE {
        var y = ssa_pop(s);
        var x = ssa_pop(s);
        if (k == SV_SHIFT || k == SV_REPLACE) && s.values[y].ty == ST_INT && sub != 30 { y = ssa_low(s, y); }
        if k == SV_BINARY && ssa_is_const(s, x) && !ssa_is_const(s, y) && ssa_simd_swaps(sub) { let t = x; x = y; y = t; }
        var imm: u64 = 0;
        var high: i64 = -1;
        if k == SV_REPLACE { imm = ins.a as u64; }
        if sub == 13 { imm = ins.u64_val; high = ssa_pure(s, SO_CONST, ST_INT, ins.u64_val2 >> 32 == 0, -1, -1, ins.u64_val2); }
        if sub == 119 || sub == 151 || sub == 183 {
            // The smaller of x and -x without signs is the size of x.
            for side in 0..2 {
                let p = if side == 0 { x } else { y };
                let q = s.values[if side == 0 { y } else { x }];
                if q.op == op - 6 && q.a >= 0 && ssa_is_zero(s, q.a) && q.b == p || q.op == op - 22 && q.a == p {
                    s.stack.push(ssa_pure(s, op - 23, ST_V128, false, p, -1, 0));
                    return;
                }
            }
        }
        // The other half of the lanes of a shuffle is a constant in c, which no instruction reads.
        s.stack.push(ssa_pure(s, op, ST_V128, false, x, y, imm, 0, high));
        return;
    }
    var x = ssa_pop(s);
    if s.values[x].ty == ST_INT && sub != 18 { x = ssa_low(s, x); }
    var ty = ST_V128;
    if k >= SV_EXTRACT { ty = if sub == 31 { ST_F32 } else if sub == 33 { ST_F64 } else { ST_INT }; }
    s.stack.push(ssa_pure(s, op, ty, ty == ST_INT && sub != 29, x, -1, if k == SV_EXTRACT { ins.a as u64 } else { 0 }));
}

// Operations of two vectors that mean the same with the operands exchanged.
fn ssa_simd_swaps(sub: u16) -> bool {
    if sub == 35 || sub == 36 || sub == 45 || sub == 46 || sub == 55 || sub == 56 || sub == 65 || sub == 66 || sub == 71 || sub == 72 { return true; }
    let op = x64_vec_binary(sub);
    if op != 0 { return x64_vec_commutes(1, op); }
    let op38 = x64_vec_sse38_binary(sub);
    if op38 != 0 { return x64_vec_commutes(2, op38); }
    return sub == 214 || sub == 228 || sub == 230 || sub == 240 || sub == 242;
}

// The operation of one instruction with its map and prefix for two vectors, or 0.
fn ssa_simd_packed(sub: u16) -> u8, u8, u8 {
    let op = x64_vec_binary(sub);
    if op != 0 { return op, 1, 1; }
    let op38 = x64_vec_sse38_binary(sub);
    if op38 != 0 { return op38, 2, 1; }
    if sub == 35 || sub == 45 || sub == 55 { return 0x74 + ((sub - 35) / 10) as! u8, 1, 1; }
    if sub == 39 || sub == 49 || sub == 59 { return 0x64 + ((sub - 35) / 10) as! u8, 1, 1; }
    if sub == 214 { return 0x29, 2, 1; }
    if sub == 217 { return 0x37, 2, 1; }
    let arith: u8[4] = [0x58, 0x5C, 0x59, 0x5E];
    if sub >= 228 && sub <= 231 { return arith[sub - 228], 1, 0; }
    if sub >= 240 && sub <= 243 { return arith[sub - 240], 1, 1; }
    return 0, 0, 0;
}

// Whether ssa_emit_simd writes the instructions itself.
fn ssa_simd_native(s: const Ssa&, v: i64) -> bool {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let k = ssa_simd_kind(x.op);
    if k == SV_SPLAT || k == SV_EXTRACT || k == SV_REPLACE || k == SV_TEST || k == SV_MASK || k == SV_TERNARY { return true; }
    if k == SV_SHIFT {
        if sub == 108 || sub == 204 { return false; }
        return sub > 109 || ssa_is_const(s, x.b);
    }
    if k == SV_UNARY {
        return !(sub == 98 || sub >= 124 && sub <= 127 || sub == 192 || sub == 251 || sub == 252 || sub == 253 || sub == 255);
    }
    return !(sub == 130 || sub == 213 || sub >= 156 && sub <= 159 || sub >= 188 && sub <= 191 || sub >= 220 && sub <= 223);
}

// ---- Lowering ----

// A constant that an instruction reads from memory stays one.
fn ssa_operand(s: Ssa&, b: i64, v: i64, constant: bool) -> i64 { return if constant && ssa_is_const(s, v) { v } else { ssa_reg(s, b, v) }; }

fn ssa_use_late(s: Ssa&, v: i64) { if !ssa_is_const(s, v) { ssa_emit_use(s, v, USE_REG, -1, true); } }

fn ssa_lower_simd(s: Ssa&, b: i64, v: i64, isa: i32) {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let k = ssa_simd_kind(x.op);
    if !ssa_simd_native(s, v) {
        let u = ssa_begin(s);
        ssa_emit_use(s, x.a, USE_ANY, LOC_XMM);
        if x.b >= 0 { ssa_emit_use(s, x.b, USE_ANY, if k == SV_SHIFT { 7 } else { LOC_XMM + 1 }); }
        ssa_finish(s, b, x.op, v, u, SSA_VOLATILE, SSA_XMM_ALL, LOC_XMM);
        return;
    }
    if ssa_tests(x.op) {
        let u = ssa_lower_compare(s, b, v);
        ssa_finish(s, b, x.op, v, u);
        return;
    }
    if !s.guarded && k == SV_EXTRACT && (sub == 29 || sub == 27) && s.values[x.a].op == 0xFD00 {
        let load = s.values[x.a];
        let off = (x.imm as i64) * (if sub == 29 { 8 } else { 4 });
        let disp = (load.b as i64) + off;
        if ssa_reaches_on(s, load.b, off) && ssa_absorb(s, b, x.a) {
            let new_op: u16 = if sub == 29 { 0x29 } else { 0x28 };
            s.values[v].op = new_op;
            s.values[v].a = load.a;
            s.values[v].b = disp as! i32;
            s.values[v].scale = load.scale;
            s.values[v].zero = sub == 27;
            s.values[v].stamp = s.ra_writes as! i32;
            let u = ssa_begin(s);
            ssa_use_load(s, v);
            ssa_finish(s, b, new_op, v, u);
            return;
        }
    }
    let p = if ssa_is_zero(s, x.a) && sub == 13 { x.a } else { ssa_reg(s, b, x.a) };
    s.values[v].a = p as! i32;
    if x.b < 0 {
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_REG);
        ssa_finish(s, b, x.op, v, u);
        return;
    }
    if k == SV_SHIFT {
        let q = x.b;
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_REG);
        // The count is reduced in R11.
        if ssa_is_const(s, q) { ssa_finish(s, b, x.op, v, u); return; }
        ssa_emit_use(s, q, USE_REG);
        ssa_finish(s, b, x.op, v, u, 0x800);
        return;
    }
    let op, _, _ = ssa_simd_packed(sub);
    if sub == 13 && ssa_byte_shift(s, v) != 0 {
        let u = ssa_begin(s);
        ssa_emit_use(s, if ssa_is_zero(s, x.b) { p } else { ssa_reg(s, b, x.b) }, USE_REG);
        ssa_finish(s, b, x.op, v, u);
        return;
    }
    let q = ssa_operand(s, b, x.b, op != 0 || sub == 14);
    let c = if k == SV_TERNARY { ssa_reg(s, b, x.c) } else { x.c };
    s.values[v].b = q as! i32;
    s.values[v].c = c as! i32;
    let u = ssa_begin(s);
    if k == SV_REPLACE {
        ssa_emit_use(s, p, USE_REG);
        ssa_emit_use(s, q, USE_REG);
        ssa_finish(s, b, x.op, v, u);
        return;
    }
    if k == SV_TERNARY || sub == 13 || sub == 14 || sub == 232 || sub == 233 || sub == 244 || sub == 245 {
        // The result is written before all operands are read.
        ssa_emit_use(s, p, USE_REG, -1, k != SV_TERNARY);
        ssa_use_late(s, q);
        if k == SV_TERNARY { ssa_use_late(s, c); }
        ssa_finish(s, b, x.op, v, u, 0, 0, -1, true);
        return;
    }
    ssa_emit_use(s, p, USE_REG);
    if !ssa_is_const(s, q) { ssa_emit_use(s, q, USE_REG); }
    ssa_finish(s, b, x.op, v, u);
}

// Operations of floating point that take more than one plain instruction, or can take a constant from memory.
fn ssa_lower_float(s: Ssa&, b: i64, v: i64) -> bool {
    let x = s.values[v];
    let op = x.op;
    if op >= 0xA8 && op <= 0xAB || op >= 0xAE && op <= 0xB1 || op == 0xFC05 || op == 0xFC07 || op == 0xB5 || op == 0xBA {
        let u = ssa_begin(s);
        ssa_emit_use(s, x.a, USE_ANY, 0);
        ssa_finish(s, b, op, v, u, SSA_VOLATILE, SSA_XMM_ALL, 0);
        if s.guarded && ssa_can_trap(op) { s.ra_writes += 1; }
        return true;
    }
    if op == 0xFC01 || op == 0xFC03 {
        let p = ssa_reg(s, b, x.a);
        s.values[v].a = p as! i32;
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_REG);
        ssa_finish(s, b, op, v, u, 0x800, 0, -1, true);
        return true;
    }
    if op == SO_FMIN || op == SO_FMAX || op >= 0x92 && op <= 0x98 || op >= 0xA0 && op <= 0xA6 {
        let k = if op < 0x92 { 8 } else if op >= 0xA0 { op - 0xA0 } else { op - 0x92 };
        var p = x.a;
        var q = x.b;
        if (k == 0 || k == 2) && ssa_is_const(s, p) && !ssa_is_const(s, q) { let t = p; p = q; q = t; }
        p = ssa_reg(s, b, p) as! i32;
        q = ssa_operand(s, b, q, k <= 3 || k == 8) as! i32;
        s.values[v].a = p;
        s.values[v].b = q;
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_REG);
        if !ssa_is_const(s, q) { ssa_emit_use(s, q, USE_REG); }
        ssa_finish(s, b, op, v, u);
        return true;
    }
    return false;
}

fn ssa_lower_select(s: Ssa&, b: i64, v: i64, isa: i32) {
    let x = s.values[v];
    let compared = s.values[x.c].folded;
    let cop = s.values[x.c].op;
    var p = x.a;
    var q = x.b;
    // The result starts as q. For the equality of floating point numbers only one order works.
    if compared && (cop == 0x5B || cop == 0x61) { let t = p; p = q; q = t; }
    else if compared && (cop == 0x5C || cop == 0x62) {}
    else if s.values[q].uses > 1 && s.values[p].uses == 1 || ssa_is_const(s, p) && !ssa_is_const(s, q) { let t = p; p = q; q = t; }
    let blend = x.ty != ST_INT && ssa_blends(s, v, isa);
    s.values[v].scale = if q == x.a && p != q { 1 } else { 0 };
    p = ssa_reg(s, b, p) as! i32;
    if blend { q = ssa_reg(s, b, q) as! i32; }
    let swapped = s.values[v].scale == 1;
    s.values[v].a = if swapped { q } else { p };
    s.values[v].b = if swapped { p } else { q };
    // The first value of the result is there before the comparison, and shares its register if it can.
    let u = ssa_begin(s);
    if !ssa_is_const(s, q) { ssa_emit_use(s, q, if blend { USE_REG } else { USE_ANY }); }
    let rest = ssa_begin(s);
    if compared { let _ = ssa_lower_compare(s, b, x.c); }
    else if ssa_lower_zero(s, b, x.c) < 0 { ssa_emit_use(s, x.c, USE_ANY); }
    ssa_emit_use(s, p, if x.ty == ST_INT && !blend { USE_ANY } else { USE_REG });
    if !blend { for i in rest..s.ra_uses.len { s.ra_uses[i].late = true; } }
    ssa_finish(s, b, SO_SELECT, v, u, 0, 0, -1, !blend);
}

// Whether a selection of floating point numbers can use the comparison as a mask.
fn ssa_blends(s: const Ssa&, v: i64, isa: i32) -> bool {
    let x = s.values[v];
    let c = s.values[x.c];
    if isa < 3 || !c.folded || c.op < 0x5B || c.op > 0x66 { return false; }
    return x.ty == (if c.op >= 0x61 { ST_F64 } else { ST_F32 });
}

// ---- Emission ----

// dst = op(p, q) where q may be a constant. pp: 0 none, 1 66, 2 F3, 3 F2.
fn ssa_vec(s: const Ssa&, a: X64Asm&, map: u8, pp: u8, op: u8, d: u8, p: u8, q: i64, pos: i64) {
    var kind = LAST_COPY;
    var src: i64 = 0;
    let c = s.values[q];
    if c.op == SO_CONST {
        kind = LAST_RIP;
        src = if c.ty == ST_V128 { x64_add_v128_rodata(a, c.imm, s.wides[c.b]) } else if c.ty == ST_F32 { x64_add_u32_rodata(a, c.imm as! u32) } else { x64_add_u64_rodata(a, c.imm) };
    } else { src = ssa_loc(s, q, pos) - 16; }
    ssa_vec_at(a, map, pp, op, d, p, kind, src);
}

fn ssa_vec_at(a: X64Asm&, map: u8, pp: u8, op: u8, d: u8, x: u8, kind: u8, y: i64) {
    if a.isa >= 3 { x64_vec_emit(a, map, pp, op, d, x, kind, y); return; }
    var p = x;
    var src = y;
    if kind == LAST_COPY && src == d as i64 && p != d {
        if x64_vec_commutes(map, op) { src = p as i64; p = d; }
        else { x64_sse_op(a, 0, 0x28, SSA_SCRATCH, d); src = SSA_SCRATCH as i64; }
    }
    if p != d { x64_sse_op(a, 0, 0x28, d, p); }
    let prefixes: u8[4] = [0, 0x66, 0xF3, 0xF2];
    if pp != 0 { a.code.push(prefixes[pp]); }
    x64_rex(a, false, d, 0, if kind == LAST_COPY { src as! u8 } else { 0 });
    a.code.push(0x0F);
    if map == 2 { a.code.push(0x38); }
    a.code.push(op);
    if kind == LAST_COPY { x64_modrm_reg(a, d, src as! u8); return; }
    a.code.push(((d & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: src, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

// The same with a register and an immediate. map 3 is 0F3A.
fn ssa_vec_imm(a: X64Asm&, map: u8, pp: u8, op: u8, d: u8, x: u8, y: u8, imm: u8) {
    if a.isa >= 3 { x64_vex_rrr(a, map, pp, false, op, d, x, y); a.code.push(imm); return; }
    var q = y;
    if q == d && x != d { x64_sse_op(a, 0, 0x28, SSA_SCRATCH, d); q = SSA_SCRATCH; }
    if x != d { x64_sse_op(a, 0, 0x28, d, x); }
    ssa_legacy_imm(a, map, pp, op, d, q, imm);
}

// An instruction that writes d without reading it.
fn ssa_unary_imm(a: X64Asm&, map: u8, pp: u8, op: u8, d: u8, y: u8, imm: u8) {
    if a.isa >= 3 { x64_vex_rrr(a, map, pp, false, op, d, 0, y); a.code.push(imm); return; }
    ssa_legacy_imm(a, map, pp, op, d, y, imm);
}

fn ssa_legacy_imm(a: X64Asm&, map: u8, pp: u8, op: u8, d: u8, y: u8, imm: u8) {
    let prefixes: u8[4] = [0, 0x66, 0xF3, 0xF2];
    if pp != 0 { a.code.push(prefixes[pp]); }
    x64_rex(a, false, d, 0, y);
    a.code.push(0x0F);
    if map == 3 { a.code.push(0x3A); }
    a.code.push(op);
    x64_modrm_reg(a, d, y);
    a.code.push(imm);
}

fn ssa_unary(a: X64Asm&, map: u8, pp: u8, op: u8, d: u8, y: u8) {
    if a.isa >= 3 { x64_vec_emit(a, map, pp, op, d, 0, LAST_COPY, y as i64); return; }
    let prefixes: u8[4] = [0, 0x66, 0xF3, 0xF2];
    if pp != 0 { a.code.push(prefixes[pp]); }
    x64_rex(a, false, d, 0, y);
    a.code.push(0x0F);
    if map == 2 { a.code.push(0x38); }
    a.code.push(op);
    x64_modrm_reg(a, d, y);
}

fn ssa_shift(a: X64Asm&, op: u8, ext: u8, d: u8, p: u8, n: u8) {
    if a.isa >= 3 { x64_vex_shift_imm(a, op, ext, d, p, n); return; }
    if p != d { x64_sse_op(a, 0, 0x28, d, p); }
    x64_sse_shift_imm(a, op, ext, d, n);
}

fn ssa_splat_rodata(a: X64Asm&, pattern: u64) -> i64 { return x64_add_v128_rodata(a, pattern, pattern); }

// 0F, 0F38 or 0F3A instruction with an operand in Wasm memory. v is a second source where isa has one.
fn ssa_vmem(a: X64Asm&, vex: bool, map: u8, pp: u8, wide: bool, op: u8, reg: u8, v: u8, index: i64, scale: u8, disp: i64) {
    let i = if index >= 0 { index as! u8 } else { 0 };
    let base, rest = ssa_base(a, disp);
    if vex {
        // The base R12 or R14 needs the inverted bit B.
        a.code.push(0xC4);
        a.code.push((0xE0 ^ ((reg & 8) << 4) ^ ((i & 8) << 3) ^ 0x20) | map);
        a.code.push((if wide { 0x80 } else { 0 }) | ((v ^ 15) << 3) | pp);
    } else {
        let prefixes: u8[4] = [0, 0x66, 0xF3, 0xF2];
        if pp != 0 { a.code.push(prefixes[pp]); }
        x64_rex(a, wide, reg, i, base);
        a.code.push(0x0F);
        if map == 2 { a.code.push(0x38); } else if map == 3 { a.code.push(0x3A); }
    }
    a.code.push(op);
    if index >= 0 { x64_modrm_sib_disp(a, reg, base, i, rest, scale); }
    else { x64_modrm_disp(a, reg, base, rest); }
}

fn ssa_emit_simd_load(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let i = ssa_index(s, x.a, pos);
    let d = ssa_result_xmm(s, v, pos);
    let sub = x.op - 0xFD00;
    let vex = a.isa >= 3;
    if sub <= 6 {
        let ops: u8[6] = [0x20, 0x30, 0x23, 0x33, 0x25, 0x35];
        ssa_vmem(a, vex, 2, 1, false, ops[sub - 1], d, 0, i, x.scale, x.b);
        return;
    }
    if sub == 0x5C { ssa_vmem(a, vex, 1, 2, false, 0x10, d, 0, i, x.scale, x.b); return; }
    if sub == 0x5D { ssa_vmem(a, vex, 1, 2, false, 0x7E, d, 0, i, x.scale, x.b); return; }
    if sub == 10 { ssa_vmem(a, vex, 1, 3, false, 0x12, d, 0, i, x.scale, x.b); return; } // movddup
    if vex {
        let ops: u8[3] = [0x78, 0x79, 0x18];
        ssa_vmem(a, true, 2, 1, false, ops[sub - 7], d, 0, i, x.scale, x.b);
        return;
    }
    if sub == 9 {
        ssa_vmem(a, false, 1, 2, false, 0x10, d, 0, i, x.scale, x.b);
        x64_shufps(a, d, d, 0);
        return;
    }
    x64_sse_op(a, 0, 0x57, d, d);
    if sub == 7 { ssa_vmem(a, false, 3, 1, false, 0x20, d, 0, i, x.scale, x.b); } else { ssa_vmem(a, false, 1, 1, false, 0xC4, d, 0, i, x.scale, x.b); }
    a.code.push(0);
    x64_sse38_rip(a, 0, d, ssa_splat_rodata(a, if sub == 7 { 0 } else { 0x0100010001000100 }));
}

fn ssa_emit_lane_load(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let i = ssa_index(s, x.a, pos);
    let d = ssa_result_xmm(s, v, pos);
    var p = ssa_xmm(s, x.c, pos);
    let lane = x.imm as! u8;
    let size = x.op - 0xFD54;
    let vex = a.isa >= 3;
    if !vex && p != d { x64_sse_op(a, 0, 0x28, d, p); p = d; }
    if size == 3 { ssa_vmem(a, vex, 1, 0, false, if lane == 0 { 0x12 } else { 0x16 }, d, p, i, x.scale, x.b); return; }
    if size == 1 { ssa_vmem(a, vex, 1, 1, false, 0xC4, d, p, i, x.scale, x.b); }
    else { ssa_vmem(a, vex, 3, 1, false, if size == 0 { 0x20 } else { 0x22 }, d, p, i, x.scale, x.b); }
    a.code.push(lane);
}

fn ssa_emit_lane_store(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let i = ssa_index(s, x.a, pos);
    let r = ssa_xmm(s, x.c, pos);
    let lane = x.imm as! u8;
    let size = x.op - 0xFD58;
    let vex = a.isa >= 3;
    if size == 3 { ssa_vmem(a, vex, 1, 0, false, if lane == 0 { 0x13 } else { 0x17 }, r, 0, i, x.scale, x.b); return; }
    if size == 2 && lane == 0 { ssa_vmem(a, vex, 1, 2, false, 0x11, r, 0, i, x.scale, x.b); return; }
    ssa_vmem(a, vex, 3, 1, false, 0x14 + size as! u8, r, 0, i, x.scale, x.b);
    a.code.push(lane);
}

// Sets the flags for a test of a whole vector and returns the condition code.
fn ssa_test_flags(s: Ssa&, a: X64Asm&, v: i64, pos: i64) -> u8 {
    let x = s.values[v];
    let p = ssa_xmm(s, x.a, pos);
    if x.op == 0xFD53 { ssa_unary(a, 2, 1, 0x17, p, p); return CC_NE; }
    // All lanes are nonzero if none equals zero.
    let size = ((x.op - 0xFD63) / 32) as! u8;
    ssa_vec_at(a, 1, 1, 0xEF, SSA_SCRATCH, SSA_SCRATCH, LAST_COPY, SSA_SCRATCH as i64);
    if size == 3 { ssa_vec_at(a, 2, 1, 0x29, SSA_SCRATCH, SSA_SCRATCH, LAST_COPY, p as i64); }
    else { ssa_vec_at(a, 1, 1, 0x74 + size, SSA_SCRATCH, SSA_SCRATCH, LAST_COPY, p as i64); }
    ssa_unary(a, 2, 1, 0x17, SSA_SCRATCH, SSA_SCRATCH);
    return CC_E;
}

fn ssa_ones(a: X64Asm&, d: u8) { ssa_vec_at(a, 1, 1, 0x76, d, d, LAST_COPY, d as i64); }

fn ssa_emit_simd(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let k = ssa_simd_kind(x.op);
    if !ssa_simd_native(s, v) { ssa_emit_simd_stack(s, a, v); return; }
    if k == SV_SPLAT { ssa_emit_splat(s, a, v, pos); return; }
    if k == SV_EXTRACT { ssa_emit_extract(s, a, v, pos); return; }
    if k == SV_REPLACE { ssa_emit_replace(s, a, v, pos); return; }
    if k == SV_MASK {
        let d = ssa_result_gpr(s, v, pos);
        let p = ssa_xmm(s, x.a, pos);
        if sub == 100 { x64_pmovmskb(a, d, p); }
        else if sub == 132 {
            ssa_vec_at(a, 1, 1, 0x63, SSA_SCRATCH, p, LAST_COPY, p as i64);
            x64_pmovmskb(a, d, SSA_SCRATCH);
            x64_alu_ri(a, false, 4, d, 0xFF);
        } else if sub == 164 { x64_movmskps(a, d, p); }
        else { x64_movmskpd(a, d, p); }
        return;
    }
    if sub == 13 {
        let n = ssa_byte_shift(s, v);
        if n != 0 {
            let from = ssa_xmm(s, if ssa_is_zero(s, x.b) { x.a } else { x.b }, pos);
            if n == SSA_MASKED {
                var masks: u64[2] = [0, 0];
                let flip: i64 = if ssa_is_zero(s, x.b) { 0 } else { 16 };
                for i in 0..16 {
                    let l = ssa_lane(x.imm, s.values[x.c].imm, i) ^ flip;
                    masks[i / 8] |= (if l < 16 { l as! u64 } else { 0x80 }) << (((i & 7) * 8) as! u32);
                }
                ssa_vec_at(a, 2, 1, 0, ssa_result_xmm(s, v, pos), from, LAST_RIP, x64_add_v128_rodata(a, masks[0], masks[1]));
                return;
            }
            ssa_shift(a, 0x73, if n > 0 { 7 } else { 3 }, ssa_result_xmm(s, v, pos), from, (if n > 0 { n } else { 0 - n }) as! u8);
            return;
        }
    }
    let early = k == SV_TERNARY || k == SV_BINARY && (sub == 13 || sub == 14 || sub == 232 || sub == 233 || sub == 244 || sub == 245);
    let d = ssa_result_xmm(s, v, if early { pos - 1 } else { pos });
    let p = ssa_xmm(s, x.a, pos);
    if k == SV_UNARY { ssa_emit_simd_unary(a, sub, d, p); return; }
    if k == SV_SHIFT { ssa_emit_simd_shift(s, a, v, pos, d, p); return; }
    if k == SV_TERNARY {
        // d is not the register of the other two.
        let q = ssa_xmm(s, x.b, pos);
        let mask = ssa_xmm(s, x.c, pos);
        let from = s.values[x.c].op;
        if a.isa == 3 && (from >= 0xFD23 && from <= 0xFD4C || from >= 0xFDD6 && from <= 0xFDDB) {
            x64_vex_rrr(a, 3, 1, false, 0x4C, d, q, p);
            a.code.push(mask << 4);
            return;
        }
        if p != d { x64_sse_op(a, 0, 0x28, d, p); }
        a.vec.end = -1;
        x64_bitselect(a, d, q, mask);
        return;
    }
    let op, map, pp = ssa_simd_packed(sub);
    if op != 0 { ssa_vec(s, a, map, pp, op, d, p, x.b, pos); return; }
    if sub == 13 { ssa_emit_shuffle(s, a, v, d, p, ssa_xmm(s, x.b, pos)); return; }
    if sub == 14 {
        let limit: u64 = 0x7070707070707070;
        if s.values[x.b].op == SO_CONST { ssa_vec(s, a, 1, 1, 0x6F, SSA_SCRATCH, 0, x.b, pos); x64_sse_rip(a, 0xDC, SSA_SCRATCH, ssa_splat_rodata(a, limit)); }
        else {
            x64_sse_op(a, 0, 0x28, SSA_SCRATCH, ssa_xmm(s, x.b, pos));
            x64_sse_rip(a, 0xDC, SSA_SCRATCH, ssa_splat_rodata(a, limit));
        }
        ssa_vec_at(a, 2, 1, 0, d, p, LAST_COPY, SSA_SCRATCH as i64);
        return;
    }
    let q = ssa_xmm(s, x.b, pos);
    if sub == 79 { ssa_vec_at(a, 1, 1, 0xDF, d, q, LAST_COPY, p as i64); return; }
    if sub >= 65 && sub <= 76 {
        let imm: u8[6] = [0, 4, 1, 1, 2, 2];
        let kind = (sub - 65) % 6;
        let swap = kind == 3 || kind == 5;
        ssa_vec_imm(a, 1, if sub >= 71 { 1 } else { 0 }, 0xC2, d, if swap { q } else { p }, if swap { p } else { q }, imm[kind]);
        return;
    }
    if sub >= 234 {
        // For equal or unordered operands the first one is the result, which is the second one of minps.
        let kind = (sub - 224) % 12;
        let single = sub < 236;
        let prefix: u8 = if single { 0 } else { 1 };
        if kind >= 10 { ssa_vec_at(a, 1, prefix, if kind == 10 { 0x5D } else { 0x5F }, d, q, LAST_COPY, p as i64); return; }
    }
    if sub == 232 || sub == 233 || sub == 244 || sub == 245 {
        // Both orders together get zeros right. Then lanes with a NaN get the canonical one.
        let single = sub < 236;
        let least = sub == 232 || sub == 244;
        let prefix: u8 = if single { 0 } else { 1 };
        let code: u8 = if least { 0x5D } else { 0x5F };
        ssa_vec_at(a, 1, prefix, code, d, p, LAST_COPY, q as i64);
        ssa_vec_at(a, 1, prefix, code, SSA_SCRATCH, q, LAST_COPY, p as i64);
        ssa_vec_at(a, 1, prefix, if least { 0x56 } else { 0x54 }, d, d, LAST_COPY, SSA_SCRATCH as i64);
        ssa_vec_imm(a, 1, prefix, 0xC2, SSA_SCRATCH, p, q, 3);
        ssa_vec_at(a, 1, prefix, 0x55, SSA_SCRATCH2, SSA_SCRATCH, LAST_COPY, d as i64);
        ssa_vec_at(a, 1, prefix, 0x54, d, SSA_SCRATCH, LAST_RIP, ssa_splat_rodata(a, if single { 0x7FC000007FC00000 } else { 0x7FF8000000000000 }));
        ssa_vec_at(a, 1, prefix, 0x56, d, d, LAST_COPY, SSA_SCRATCH2 as i64);
        return;
    }
    if sub >= 215 && sub <= 219 {
        // ne, lt, gt, le, ge of 64 bits
        if sub == 215 { ssa_vec_at(a, 2, 1, 0x29, d, p, LAST_COPY, q as i64); }
        else {
            let swap = sub == 216 || sub == 219;
            ssa_vec_at(a, 2, 1, 0x37, d, if swap { q } else { p }, LAST_COPY, if swap { p as i64 } else { q as i64 });
        }
        if sub == 215 || sub >= 218 { ssa_ones(a, SSA_SCRATCH); ssa_vec_at(a, 1, 1, 0xEF, d, d, LAST_COPY, SSA_SCRATCH as i64); }
        return;
    }
    if sub >= 36 && sub <= 64 {
        let size = ((sub - 35) / 10) as! u8;
        let pred = (sub - 35) % 10; // eq ne lt_s lt_u gt_s gt_u le_s le_u ge_s ge_u
        if pred == 1 { ssa_vec_at(a, 1, 1, 0x74 + size, d, p, LAST_COPY, q as i64); }
        else if pred & 1 == 0 {
            let swap = pred == 2 || pred == 8;
            ssa_vec_at(a, 1, 1, 0x64 + size, d, if swap { q } else { p }, LAST_COPY, if swap { p as i64 } else { q as i64 });
        } else {
            // a <= b if the smaller of both is a, and a >= b if the larger one is.
            let least = pred == 7 || pred == 5;
            let mins: u8[3] = [0xDA, 0x3A, 0x3B];
            let maxs: u8[3] = [0xDE, 0x3E, 0x3F];
            ssa_vec_at(a, if size == 0 { 1 } else { 2 }, 1, if least { mins[size] } else { maxs[size] }, SSA_SCRATCH, p, LAST_COPY, q as i64);
            ssa_vec_at(a, 1, 1, 0x74 + size, d, p, LAST_COPY, SSA_SCRATCH as i64);
        }
        if pred == 1 || pred == 3 || pred == 5 || pred == 6 || pred == 8 {
            ssa_ones(a, SSA_SCRATCH);
            ssa_vec_at(a, 1, 1, 0xEF, d, d, LAST_COPY, SSA_SCRATCH as i64);
        }
        return;
    }
    s.failed = true;
}

fn ssa_emit_simd_unary(a: X64Asm&, sub: u16, d: u8, p: u8) {
    if sub == 77 {
        ssa_ones(a, SSA_SCRATCH);
        ssa_vec_at(a, 1, 1, 0xEF, d, p, LAST_COPY, SSA_SCRATCH as i64);
        return;
    }
    if sub == 94 { ssa_unary(a, 1, 1, 0x5A, d, p); return; }
    if sub == 95 { ssa_unary(a, 1, 0, 0x5A, d, p); return; }
    if sub >= 103 && sub <= 106 || sub == 116 || sub == 117 || sub == 122 || sub == 148 {
        let modes: u8[4] = [0x0A, 0x09, 0x0B, 0x08];
        let mode = if sub <= 106 { sub - 103 } else if sub == 122 { 2 } else if sub == 148 { 3 } else { sub - 116 };
        ssa_unary_imm(a, 3, 1, if sub <= 106 { 0x08 } else { 0x09 }, d, p, modes[mode]);
        return;
    }
    if sub == 248 || sub == 249 {
        if p != d { x64_sse_op(a, 0, 0x28, d, p); }
        a.vec.end = -1;
        x64_vec_trunc_sat_f32(a, sub == 249, d, SSA_SCRATCH2, SSA_SCRATCH);
        return;
    }
    if sub == 250 { ssa_unary(a, 1, 0, 0x5B, d, p); return; }
    if sub == 254 { ssa_unary(a, 1, 2, 0xE6, d, p); return; }
    if sub >= 224 {
        let kind = (sub - 224) % 12;
        let single = sub < 236;
        let prefix: u8 = if single { 0 } else { 1 };
        if kind == 3 { ssa_unary(a, 1, prefix, 0x51, d, p); return; }
        let sign: u64 = if single { 0x8000000080000000 } else { 0x8000000000000000 };
        if kind == 0 { ssa_vec_at(a, 1, prefix, 0x54, d, p, LAST_RIP, ssa_splat_rodata(a, ~sign)); }
        else { ssa_vec_at(a, 1, prefix, 0x57, d, p, LAST_RIP, ssa_splat_rodata(a, sign)); }
        return;
    }
    let group = ((sub - 96) / 32) as! u8;
    let kind = sub % 32;
    if kind == 0 { ssa_unary(a, 2, 1, 0x1C + group, d, p); return; }
    if kind == 1 {
        let subtract: u8[4] = [0xF8, 0xF9, 0xFA, 0xFB];
        let from = if p == d { SSA_SCRATCH } else { d };
        ssa_vec_at(a, 1, 1, 0xEF, from, from, LAST_COPY, from as i64);
        ssa_vec_at(a, 1, 1, subtract[group], if a.isa >= 3 { d } else { from }, from, LAST_COPY, p as i64);
        if a.isa < 3 && from != d { x64_sse_op(a, 0, 0x28, d, from); }
        return;
    }
    // Extensions: low_s, high_s, low_u, high_u.
    let ops: u8[4] = [0, 0x20, 0x23, 0x25];
    var from = p;
    if kind == 8 || kind == 10 { ssa_unary_imm(a, 1, 1, 0x70, SSA_SCRATCH, p, 0xEE); from = SSA_SCRATCH; }
    ssa_unary(a, 2, 1, ops[group] + (if kind >= 9 { 0x10 } else { 0 }), d, from);
}

fn ssa_emit_simd_shift(s: Ssa&, a: X64Asm&, v: i64, pos: i64, d: u8, p: u8) {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let group = ((sub - 96) / 32) as! u8;
    let kind = sub % 32 - 11; // shl, shr_s, shr_u
    let bits = (8 as u64) << (group as u32);
    let exts: u8[3] = [6, 4, 2];
    if s.values[x.b].op == SO_CONST {
        let n = s.values[x.b].imm & (bits - 1);
        if n == 0 { if p != d { x64_sse_op(a, 0, 0x28, d, p); } return; }
        if group == 0 {
            // Shift words, then clear the bits that came from the other byte.
            ssa_shift(a, 0x71, exts[kind], d, p, n as! u8);
            let mask = if kind == 0 { 0xFF << (n as! u32) & 0xFF } else { (0xFF as u64) >> (n as! u32) };
            ssa_vec_at(a, 1, 1, 0xDB, d, d, LAST_RIP, ssa_splat_rodata(a, mask * 0x0101010101010101));
            return;
        }
        ssa_shift(a, 0x70 + group, exts[kind], d, p, n as! u8);
        return;
    }
    let q = ssa_index(s, x.b, pos) as! u8;
    x64_mov_rr(a, false, R11, q);
    x64_alu_ri(a, false, 4, R11, (bits - 1) as! i32);
    x64_movd_xmm_gpr(a, SSA_SCRATCH, R11);
    let ops: u8[3] = [0xF0, 0xE0, 0xD0];
    ssa_vec_at(a, 1, 1, ops[kind] + group, d, p, LAST_COPY, SSA_SCRATCH as i64);
}

fn ssa_emit_splat(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let d = ssa_result_xmm(s, v, pos);
    if sub == 19 {
        let p = ssa_xmm(s, x.a, pos);
        if a.isa >= 3 { ssa_unary(a, 2, 1, 0x18, d, p); } else { x64_pshufd(a, d, p, 0); }
        return;
    }
    if sub == 20 { let p = ssa_xmm(s, x.a, pos); ssa_unary(a, 1, 3, 0x12, d, p); return; } // movddup
    let r = ssa_index(s, x.a, pos) as! u8;
    if sub == 18 { x64_movq_xmm_gpr(a, d, r); } else { x64_movd_xmm_gpr(a, d, r); }
    a.vec.end = -1;
    if a.isa >= 3 {
        let ops: u8[4] = [0x78, 0x79, 0x58, 0x59];
        ssa_unary(a, 2, 1, ops[sub - 15], d, d);
        return;
    }
    if sub == 15 { x64_sse38_rip(a, 0, d, ssa_splat_rodata(a, 0)); }
    else if sub == 16 { x64_sse38_rip(a, 0, d, ssa_splat_rodata(a, 0x0100010001000100)); }
    else { x64_pshufd(a, d, d, if sub == 17 { 0 } else { 0x44 }); }
}

fn ssa_emit_extract(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let lane = x.imm as! u8;
    let p = ssa_xmm(s, x.a, pos);
    if sub == 31 || sub == 33 {
        let d = ssa_result_xmm(s, v, pos);
        if lane == 0 { if p != d { x64_sse_op(a, 0, 0x28, d, p); } return; }
        ssa_unary_imm(a, 1, 1, 0x70, d, p, if sub == 31 { lane } else { 0xEE });
        return;
    }
    let d = ssa_result_gpr(s, v, pos);
    if sub == 21 || sub == 22 {
        x64_pextrb(a, d, p, lane);
        if sub == 21 { x64_movsx_r8(a, false, d, d); }
    } else if sub == 24 || sub == 25 {
        x64_pextrw(a, d, p, lane);
        if sub == 24 { x64_movsx_r16(a, false, d, d); }
    } else if sub == 27 { if lane == 0 { x64_movd_gpr_xmm(a, d, p); } else { x64_pextrd(a, d, p, lane); } }
    else if lane == 0 { x64_movq_gpr_xmm(a, d, p); }
    else { x64_pextrq(a, d, p, lane); }
}

fn ssa_emit_replace(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let sub = x.op - 0xFD00;
    let lane = x.imm as! u8;
    let d = ssa_result_xmm(s, v, pos);
    let p = ssa_xmm(s, x.a, pos);
    if sub == 32 { ssa_vec_imm(a, 3, 1, 0x21, d, p, ssa_xmm(s, x.b, pos), lane << 4); return; } // insertps
    if sub == 34 {
        let q = ssa_xmm(s, x.b, pos);
        // movsd keeps the upper half of p, unpcklpd takes the lower halves of both.
        ssa_vec_at(a, 1, if lane == 0 { 3 } else { 1 }, if lane == 0 { 0x10 } else { 0x14 }, d, p, LAST_COPY, q as i64);
        return;
    }
    let r = ssa_index(s, x.b, pos) as! u8;
    let wide = sub == 30;
    let word = sub == 26;
    let op: u8 = if word { 0xC4 } else if sub == 23 { 0x20 } else { 0x22 };
    if a.isa >= 3 { x64_vex_rrr(a, if word { 1 } else { 3 }, 1, wide, op, d, p, r); a.code.push(lane); return; }
    if p != d { x64_sse_op(a, 0, 0x28, d, p); }
    a.code.push(0x66);
    x64_rex(a, wide, d, 0, r);
    a.code.push(0x0F);
    if !word { a.code.push(0x3A); }
    a.code.push(op);
    x64_modrm_reg(a, d, r);
    a.code.push(lane);
}

fn ssa_lane(lo: u64, hi: u64, i: i64) -> i64 { return ((if i < 8 { lo >> ((i * 8) as! u32) } else { hi >> ((i * 8 - 64) as! u32) }) & 31) as! i64; }

// d is not p or q.
fn ssa_emit_shuffle(s: Ssa&, a: X64Asm&, v: i64, d: u8, p: u8, q: u8) {
    let x = s.values[v];
    var lo = x.imm;
    var hi = s.values[x.c].imm;
    if x.a == x.b { lo = lo & 0x0F0F0F0F0F0F0F0F; hi = hi & 0x0F0F0F0F0F0F0F0F; }
    var lanes: i64[16] = [0; 16];
    var first = false;
    var second = false;
    for i in 0..16 { lanes[i] = ssa_lane(lo, hi, i); if lanes[i] < 16 { first = true; } else { second = true; } }
    if !first {
        // Only the second operand.
        for i in 0..16 { lanes[i] -= 16; }
        ssa_shuffle_one(a, lanes, d, q);
        return;
    }
    if !second { ssa_shuffle_one(a, lanes, d, p); return; }
    // Interleaved halves.
    for size in 0..4 {
        let n = 1 << size;
        for side in 0..4 {
            let high = side & 1 != 0;
            let swap = side >= 2;
            var same = true;
            for i in 0..16 {
                let unit = i / n;
                let from = (unit / 2 + (if high { 8 / n } else { 0 })) * n + i % n + (if (unit & 1 == 1) != swap { 16 } else { 0 });
                if lanes[i] != from { same = false; break; }
            }
            if !same { continue; }
            let op: u8 = if size == 3 { 0x6C } else { 0x60 + size as! u8 };
            let add: u8 = if !high { 0 } else if size == 3 { 1 } else { 8 };
            ssa_vec_at(a, 1, 1, op + add, d, if swap { q } else { p }, LAST_COPY, if swap { p as i64 } else { q as i64 });
            return;
        }
    }
    // A run of 16 bytes out of both.
    for swap in 0..2 {
        let start = if swap == 1 { lanes[0] ^ 16 } else { lanes[0] };
        var run = start > 0 && start < 16;
        for i in 0..16 { let l = if swap == 1 { lanes[i] ^ 16 } else { lanes[i] }; if l != start + i { run = false; break; } }
        if run {
            ssa_vec_imm(a, 3, 1, 0x0F, d, if swap == 1 { p } else { q }, if swap == 1 { q } else { p }, start as! u8);
            return;
        }
    }
    // Words of four bytes: two from one operand, then two from the other.
    var words: i64[4] = [0; 4];
    var whole = true;
    for i in 0..4 {
        words[i] = lanes[i * 4] / 4;
        for j in 0..4 { if lanes[i * 4 + j] != words[i] * 4 + j { whole = false; } }
    }
    if whole && words[0] / 4 == words[1] / 4 && words[2] / 4 == words[3] / 4 {
        let imm = (words[0] & 3) | (words[1] & 3) << 2 | (words[2] & 3) << 4 | (words[3] & 3) << 6;
        ssa_vec_imm(a, 1, 0, 0xC6, d, if words[0] < 4 { p } else { q }, if words[2] < 4 { p } else { q }, imm as! u8);
        return;
    }
    // A choice between the operands for each lane.
    var blend: u64 = 0;
    var fixed = true;
    for i in 0..8 {
        let l = lanes[i * 2];
        if l & 15 != i * 2 || lanes[i * 2 + 1] != l + 1 { fixed = false; break; }
        if l >= 16 { blend |= (1 as u64) << (i as! u32); }
    }
    if fixed { ssa_vec_imm(a, 3, 1, 0x0E, d, p, q, blend as! u8); return; }
    var masks: u64[4] = [0; 4];
    for i in 0..16 {
        let at = if i < 8 { 0 } else { 1 };
        let shift = ((i & 7) * 8) as! u32;
        let l = lanes[i];
        masks[at] |= (if l < 16 { l as! u64 } else { 0x80 }) << shift;
        masks[at + 2] |= (if l >= 16 { (l - 16) as! u64 } else { 0x80 }) << shift;
    }
    ssa_vec_at(a, 2, 1, 0, d, p, LAST_RIP, x64_add_v128_rodata(a, masks[0], masks[1]));
    ssa_vec_at(a, 2, 1, 0, SSA_SCRATCH, q, LAST_RIP, x64_add_v128_rodata(a, masks[2], masks[3]));
    ssa_vec_at(a, 1, 1, 0xEB, d, d, LAST_COPY, SSA_SCRATCH as i64);
}

fn ssa_shuffle_one(a: X64Asm&, lanes: const i64[16]&, d: u8, p: u8) {
    var words: i64[4] = [0; 4];
    var whole = true;
    var same = true;
    for i in 0..16 { if lanes[i] != i { same = false; } }
    if same { x64_sse_op(a, 0, 0x28, d, p); return; }
    for i in 0..4 {
        words[i] = lanes[i * 4] / 4;
        for j in 0..4 { if lanes[i * 4 + j] != words[i] * 4 + j { whole = false; } }
    }
    if whole { ssa_unary_imm(a, 1, 1, 0x70, d, p, (words[0] | words[1] << 2 | words[2] << 4 | words[3] << 6) as! u8); return; }
    var masks: u64[2] = [0, 0];
    for i in 0..16 { masks[i / 8] |= (lanes[i] as! u64) << (((i & 7) * 8) as! u32); }
    ssa_vec_at(a, 2, 1, 0, d, p, LAST_RIP, x64_add_v128_rodata(a, masks[0], masks[1]));
}

const SSA_MASKED: i64 = 100;

// b is the upper half of a vector.
fn ssa_is_zero(s: const Ssa&, v: i64) -> bool {
    let x = s.values[v];
    return x.op == SO_CONST && x.imm == 0 && (x.ty != ST_V128 || x.b == 0);
}

// For a shuffle with zeros: n if it moves the bytes of its other operand up by n, negative if it moves them down,
// or SSA_MASKED if they move otherwise. 0 without zeros.
fn ssa_byte_shift(s: const Ssa&, v: i64) -> i64 {
    let x = s.values[v];
    let zero = ssa_is_zero(s, x.b);
    if !zero && !ssa_is_zero(s, x.a) || zero && ssa_is_zero(s, x.a) { return 0; }
    let flip: i64 = if zero { 0 } else { 16 };
    var shift = SSA_MASKED;
    for side in 0..2 {
        for n in 1..16 {
            var same = true;
            for i in 0..16 {
                let l = ssa_lane(x.imm, s.values[x.c].imm, i) ^ flip;
                let from = if side == 0 { i - n } else { i + n };
                if from >= 0 && from < 16 { if l != from { same = false; break; } }
                else if l < 16 { same = false; break; }
            }
            if same { shift = if side == 0 { n } else { 0 - n }; }
        }
    }
    return shift;
}

// The operands are in XMM0 and XMM1 or RDI, and the result goes to XMM0.
fn ssa_emit_simd_stack(s: Ssa&, a: X64Asm&, v: i64) {
    let x = s.values[v];
    let vex = a.vex;
    a.vex = false;
    let shift = ssa_simd_kind(x.op) == SV_SHIFT;
    let bytes: i32 = if x.b < 0 { 16 } else if shift { 24 } else { 32 };
    x64_sub_ri(a, true, RSP, bytes);
    x64_movdqu_mr(a, RSP, bytes - 16, 0);
    if shift { x64_mov_mr(a, true, RSP, 0, RDI); } else if x.b >= 0 { x64_movdqu_mr(a, RSP, 0, 1); }
    let ins = wdec::Instruction { opcode: x.op, .. };
    if !x64_vector(a, ins, false, -1, false) { s.failed = true; }
    x64_movdqu_rm(a, 0, RSP, 0);
    x64_add_ri(a, true, RSP, 16);
    a.last_push_end = -1;
    a.vec.end = -1;
    a.vex = vex;
}

fn ssa_emit_select(s: Ssa&, a: X64Asm&, v: i64, pos: i64, fwd: const SsaFwd&) {
    let x = s.values[v];
    let cond = s.values[x.c];
    if x.ty != ST_INT && ssa_blends(s, v, a.isa) {
        // eq ne lt gt le ge
        let imm: u8[6] = [0, 4, 1, 1, 2, 2];
        let double = cond.op >= 0x61;
        let k = if double { cond.op - 0x61 } else { cond.op - 0x5B };
        let swap = k == 3 || k == 5;
        // One of the operands may be a constant that ucomiss would read from memory.
        let p = ssa_mask_operand(s, a, if swap { cond.b } else { cond.a }, pos);
        let q = ssa_mask_operand(s, a, if swap { cond.a } else { cond.b }, pos);
        x64_vex_rrr(a, 1, if double { 3 } else { 2 }, false, 0xC2, SSA_SCRATCH, p, q);
        a.code.push(imm[k]);
        x64_vex_rrr(a, 3, 1, false, if double { 0x4B } else { 0x4A }, ssa_result_xmm(s, v, pos), ssa_xmm(s, x.b, pos), ssa_xmm(s, x.a, pos));
        a.code.push(SSA_SCRATCH << 4);
        return;
    }
    // The result starts as one of the values and takes the other one if the condition says so.
    let swapped = x.scale == 1;
    let first = if swapped { x.a } else { x.b };
    let other = if swapped { x.b } else { x.a };
    let to = ssa_loc(s, v, pos + 1);
    let from = if x.ty == ST_INT { ssa_fwd_loc(s, fwd, first, pos) } else { ssa_loc(s, first, pos) };
    if x.ty == ST_INT && !ssa_is_gpr(to) || x.ty != ST_INT && !ssa_is_xmm(to) { s.failed = true; return; }
    if from != to { ssa_move(s, a, SsaMove { from: from, to: to, value: first, result: v, .. }); }
    var sfwd = fwd;
    if from != to && ssa_is_gpr(to) {
        if x.ty == ST_INT && first >= 0 && s.values[first].ty == ST_INT { ssa_fwd_set_reg(sfwd, to, first, s.values[first].zero); }
        else { ssa_fwd_set_reg(sfwd, to, -1, false); }
    }
    var cc = ssa_condition(s, a, x.c, pos, sfwd);
    // Lowering chose the order so that both kinds of equality end up as `not equal or unordered`.
    let parity = cc == 0xFE || cc == 0xFD;
    if parity { cc = CC_NE; } else if swapped { cc = cc ^ 1; }
    if x.ty == ST_INT {
        let d = to as! u8;
        let l = ssa_fwd_loc(s, sfwd, other, pos);
        let wide = !x.zero;
        for i in 0..2 {
            if i == 1 && !parity { break; }
            let code = if i == 0 { cc } else { CC_P };
            if ssa_is_gpr(l) { x64_cmovcc(a, wide, code, d, l as! u8); }
            else if ssa_is_memory(l) {
                x64_rex(a, wide, d, 0, RSP);
                a.code.append([0x0F, 0x40 + code]);
                x64_modrm_disp(a, d, RSP, ssa_offset(s, l));
            } else { s.failed = true; }
        }
        return;
    }
    let done = x64_new_label(a);
    if parity {
        let take = x64_new_label(a);
        x64_jcc(a, CC_P, take);
        x64_jcc(a, CC_E, done);
        x64_bind(a, take);
    } else { x64_jcc(a, cc ^ 1, done); }
    x64_sse_op(a, 0, 0x28, (to - 16) as! u8, ssa_xmm(s, other, pos));
    x64_bind(a, done);
}

fn ssa_mask_operand(s: Ssa&, a: X64Asm&, v: i64, pos: i64) -> u8 {
    if s.values[v].op != SO_CONST { return ssa_xmm(s, v, pos); }
    ssa_put_const(s, a, v, 16 + SSA_SCRATCH as i64);
    return SSA_SCRATCH;
}

fn ssa_emit_float(s: Ssa&, a: X64Asm&, v: i64, pos: i64, traps: X64Traps) -> bool {
    let x = s.values[v];
    let op = x.op;
    if op == SO_FMIN || op == SO_FMAX {
        ssa_vec(s, a, 1, if x.ty == ST_F32 { 2 } else { 3 }, if op == SO_FMIN { 0x5D } else { 0x5F }, ssa_result_xmm(s, v, pos), ssa_xmm(s, x.a, pos), x.b, pos);
        return true;
    }
    if op >= 0x8B && op <= 0xA6 {
        let single = op <= 0x98;
        let pp: u8 = if single { 2 } else { 3 };
        let packed: u8 = if single { 0 } else { 1 };
        let d = ssa_result_xmm(s, v, pos);
        let p = ssa_xmm(s, x.a, pos);
        let k = if single { op - 0x8B } else { op - 0x99 };
        let sign: u64 = if single { 0x8000000080000000 } else { 0x8000000000000000 };
        if k == 0 { ssa_vec_at(a, 1, packed, 0x54, d, p, LAST_RIP, ssa_splat_rodata(a, ~sign)); }
        else if k == 1 { ssa_vec_at(a, 1, packed, 0x57, d, p, LAST_RIP, ssa_splat_rodata(a, sign)); }
        else if k <= 5 {
            // The packed form does not wait for the old value of its result.
            let modes: u8[4] = [0x0A, 0x09, 0x0B, 0x08];
            ssa_unary_imm(a, 3, 1, if single { 0x08 } else { 0x09 }, d, p, modes[k - 2]);
        } else if k == 6 { ssa_vec_at(a, 1, pp, 0x51, d, p, LAST_COPY, p as i64); }
        else if k <= 10 {
            let ops: u8[4] = [0x58, 0x5C, 0x59, 0x5E];
            ssa_vec(s, a, 1, pp, ops[k - 7], d, p, x.b, pos);
        } else if k == 13 {
            let q = ssa_xmm(s, x.b, pos);
            ssa_vec_at(a, 1, packed, 0x54, SSA_SCRATCH, q, LAST_RIP, ssa_splat_rodata(a, sign));
            ssa_vec_at(a, 1, packed, 0x54, d, p, LAST_RIP, ssa_splat_rodata(a, ~sign));
            ssa_vec_at(a, 1, packed, 0x56, d, d, LAST_COPY, SSA_SCRATCH as i64);
        } else {
            let q = ssa_xmm(s, x.b, pos);
            let least = k == 11;
            let nan = x64_new_label(a);
            let plain = x64_new_label(a);
            let done = x64_new_label(a);
            if single { x64_ucomiss(a, p, q); } else { x64_ucomisd(a, p, q); }
            x64_jcc(a, CC_P, nan);
            x64_jcc(a, CC_NE, plain);
            // Equal numbers differ at most in the sign of zero.
            ssa_vec_at(a, 1, packed, if least { 0x56 } else { 0x54 }, d, p, LAST_COPY, q as i64);
            x64_jmp(a, done);
            x64_bind(a, nan);
            if single { x64_movss_rip(a, d, x64_add_u32_rodata(a, 0x7FC00000)); } else { x64_movsd_rip(a, d, x64_add_u64_rodata(a, 0x7FF8000000000000)); }
            x64_jmp(a, done);
            x64_bind(a, plain);
            ssa_vec_at(a, 1, pp, if least { 0x5D } else { 0x5F }, d, p, LAST_COPY, q as i64);
            x64_bind(a, done);
        }
        return true;
    }
    if op >= 0xA8 && op <= 0xAB { x64_fp_to_int(a, op - 0xA8, false, traps.overflow, traps.invalid_conversion); return true; }
    if op >= 0xAE && op <= 0xB1 { x64_fp_to_int(a, op - 0xAE + 4, false, traps.overflow, traps.invalid_conversion); return true; }
    if op == 0xFC05 || op == 0xFC07 { x64_fp_to_int(a, op - 0xFC00, true, -1, -1); return true; }
    if op == 0xB5 || op == 0xBA { x64_u64_to_fp(a, op == 0xBA); return true; }
    if op == 0xB2 || op == 0xB3 || op == 0xB4 || op == 0xB7 || op == 0xB8 || op == 0xB9 {
        x64_cvtsi2fp(a, op != 0xB2 && op != 0xB7, op >= 0xB7, ssa_result_xmm(s, v, pos), ssa_index(s, x.a, pos) as! u8);
        return true;
    }
    if op >= 0xFC00 && op <= 0xFC07 {
        let double = op & 2 != 0;
        let unsigned = op & 1 != 0;
        let wide = op >= 0xFC04;
        let p = ssa_xmm(s, x.a, pos);
        let done = x64_new_label(a);
        let high = x64_new_label(a);
        let d = ssa_result_gpr(s, v, if unsigned { pos - 1 } else { pos });
        x64_cvttfp2si(a, wide || unsigned, double, d, p);
        if unsigned {
            // Every number below 2^32 is right already.
            x64_mov_rr(a, false, R11, d);
            x64_cmp_rr(a, true, R11, d);
            x64_jcc(a, CC_E, done);
        } else {
            // Only the smallest number overflows here. It also stands for everything that does not fit.
            x64_cmp_ri(a, wide, d, 1);
            x64_jcc(a, CC_NO, done);
        }
        x64_sse_op(a, 0, 0x57, SSA_SCRATCH, SSA_SCRATCH);
        if double { x64_ucomisd(a, p, SSA_SCRATCH); } else { x64_ucomiss(a, p, SSA_SCRATCH); }
        x64_jcc(a, CC_A, high);
        if !unsigned { x64_jcc(a, CC_NP, done); }
        x64_xor_rr(a, false, d, d);
        x64_jmp(a, done);
        x64_bind(a, high);
        x64_mov_ri_opt(a, wide, d, if unsigned { 0xFFFFFFFF } else if wide { 0x7FFFFFFFFFFFFFFF } else { 0x7FFFFFFF });
        x64_bind(a, done);
        return true;
    }
    return false;
}
