namespace waot;

import std;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;

// Straight-line, non-trapping integer leaves. Defer loads of immutable
// arguments and constants until their consumer. A local.set renames the
// value, so earlier local.get copies keep their original register.
struct IntegerValue {
    reg: u8 = 255,
    offset: i32 = -1,
    bits: u64 = 0,
}

fn integer_live(reg: u8, local: IntegerValue, stack: const IntegerValue[:]) -> bool {
    if local.reg == reg { return true; }
    for v in stack { if v.reg == reg { return true; } }
    return false;
}

fn integer_free(local: IntegerValue, stack: const IntegerValue[:]) -> u8 {
    let regs: u8[7] = [RAX,RCX,RDX,RSI,RDI,R8,R9];
    for reg in regs { if !integer_live(reg,local,stack) { return reg; } }
    return 255;
}

fn integer_load(a: X64Asm&, wide: bool, reg: u8, v: IntegerValue) {
    if v.reg != 255 {
        if v.reg != reg { x64_mov_rr(a,wide,reg,v.reg); }
    } else if v.offset >= 0 { x64_mov_rm(a,wide,reg,RSP,v.offset); }
    else if wide && v.bits > 0xffffffff { x64_mov_ri64(a,reg,v.bits); }
    else { x64_mov_ri32(a,reg,v.bits as! u32); }
}

// The low three ALU opcode bits distinguish r/m, register and immediate
// operands. Use the same group number for compare and arithmetic.
fn integer_alu(a: X64Asm&, wide: bool, group: u8, lhs: IntegerValue, rhs: IntegerValue) -> bool {
    let reg = lhs.reg;
    if rhs.reg != 255 {
        if reg == 255 { return false; }
        x64_alu_rr(a,wide,group*8+1,reg,rhs.reg);
    } else if rhs.offset >= 0 {
        if reg == 255 { return false; }
        x64_rex(a,wide,reg,0,RSP);
        a.code.push(group*8+3);
        x64_modrm_disp(a,reg,RSP,rhs.offset);
    } else {
        let imm = rhs.bits as! i32;
        if wide && (imm as i64 as! u64) != rhs.bits { return false; }
        let short = imm >= -128 && imm <= 127;
        x64_rex(a,wide,0,0,if reg == 255 { RSP } else { reg });
        a.code.push(if short { 0x83 } else { 0x81 });
        if reg == 255 { x64_modrm_disp(a,group,RSP,lhs.offset); }
        else { x64_modrm_reg(a,group,reg); }
        if short { a.code.push(imm as! u8); }
        else { binary::write_i32le(a.code,imm); }
    }
    return true;
}

let INTEGER_CC: u8[10] = [CC_E,CC_NE,CC_L,CC_B,CC_G,CC_A,CC_LE,CC_BE,CC_GE,CC_AE];

fn integer_kind(kind: wtype::ValKind) -> bool {
    return kind == wtype::ValKind.I32 || kind == wtype::ValKind.I64;
}

// No labels, fixups, calls or safepoints are emitted here. On unsupported
// operations or register pressure the caller rewinds just the text buffer.
fn store_integer_leaf(a: X64Asm&, m: const wdec::Module&, bi: i64, incoming: i32) -> bool {
    let b = m.bodies[bi];
    let ty = m.subtypes[m.functions[bi]];
    if b.locals_len > 1 || b.stack_peak > 8 || ty.len2 != 1 { return false; }
    let result = m.val_types[ty.start2].kind;
    if !integer_kind(result) { return false; }
    if b.locals_len != 0 && !integer_kind(m.local_types[b.locals_start].kind) { return false; }
    for i in ty.len1 { if !integer_kind(m.val_types[ty.start1+i].kind) { return false; } }
    var local = IntegerValue {};
    var values: IntegerValue[8] = [IntegerValue {};8];
    var sp: i64 = 0;
    for ip in b.insns_start..b.insns_start+b.insns_len-1 {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x20 || op == 0x41 || op == 0x42 {
            if sp == 8 { return false; }
            if op == 0x20 {
                if ins.a < ty.len1 { values[sp] = IntegerValue { offset: incoming-8*(ins.a as i32), .. }; }
                else { values[sp] = local; }
            } else { values[sp] = IntegerValue { bits: if op == 0x41 { ins.a as u64 } else { ins.u64_val }, .. }; }
            sp += 1;
            continue;
        }
        if op == 0x21 || op == 0x22 {
            if ins.a != ty.len1 || sp < 1 { return false; }
            local = values[sp-1];
            if op == 0x21 { sp -= 1; }
            continue;
        }
        if op == 0xad {
            // Every i32 register write clears the upper half. A deferred
            // stack argument still needs a narrow read before extension.
            if sp < 1 { return false; }
            if values[sp-1].offset >= 0 {
                let reg = integer_free(local,values[..sp]);
                if reg == 255 { return false; }
                integer_load(a,false,reg,values[sp-1]);
                values[sp-1] = IntegerValue { reg: reg, .. };
            }
            continue;
        }
        if sp < 2 { return false; }
        let lhs = values[sp-2];
        let rhs = values[sp-1];
        sp -= 1;
        if (op >= 0x46 && op <= 0x4f) || (op >= 0x51 && op <= 0x5a) {
            let wide = op >= 0x51;
            let k = if wide { op-0x51 } else { op-0x46 };
            let reg = integer_free(local,values[..sp+1]);
            if reg == 255 { return false; }
            x64_xor_rr(a,false,reg,reg);
            var left = lhs;
            if lhs.reg == 255 && (lhs.offset < 0 || rhs.reg != 255 || rhs.offset >= 0) {
                integer_load(a,wide,R10,lhs);
                left = IntegerValue { reg: R10, .. };
            }
            if !integer_alu(a,wide,7,left,rhs) { return false; }
            x64_setcc(a,INTEGER_CC[k],reg);
            values[sp-1] = IntegerValue { reg: reg, .. };
            continue;
        }
        if !((op >= 0x6a && op <= 0x78) || (op >= 0x7c && op <= 0x8a)) { return false; }
        let wide = op >= 0x7c;
        let k = if wide { op-0x7c } else { op-0x6a };
        var reg = lhs.reg;
        if reg == 255 || integer_live(reg,local,values[..sp-1]) {
            reg = integer_free(local,values[..sp+1]);
            if reg == 255 { return false; }
            integer_load(a,wide,reg,lhs);
        }
        let dst = IntegerValue { reg: reg, .. };
        if k >= 10 {
            if rhs.reg != 255 || rhs.offset >= 0 { return false; }
            let shifts: u8[5] = [4,7,5,0,1];
            x64_shift_imm(a,wide,shifts[k-10],reg,rhs.bits as! u8);
        } else {
            let groups: u8[10] = [0,5,255,255,255,255,255,4,1,6];
            if groups[k] == 255 || !integer_alu(a,wide,groups[k],dst,rhs) { return false; }
        }
        values[sp-1] = dst;
    }
    if sp != 1 { return false; }
    integer_load(a,result == wtype::ValKind.I64,RAX,values[0]);
    return true;
}
