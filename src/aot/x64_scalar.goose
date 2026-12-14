namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;

// Register convention for unary integer expressions. Ordinary callers
// still use the stack ABI. Recursive calls enter directly with the argument
// in RDI and return in RAX. RSI holds the pending associative reduction.
fn scalar_binary(a: X64Asm&, wide: bool, op: u16, dst: u8, src: u8) {
    if op == 0x6A || op == 0x7C { x64_add_rr(a, wide, dst, src); }
    else if op == 0x6B || op == 0x7D { x64_sub_rr(a, wide, dst, src); }
    else if op == 0x6C || op == 0x7E { x64_imul_rr(a, wide, dst, src); }
    else if op == 0x71 || op == 0x83 { x64_and_rr(a, wide, dst, src); }
    else if op == 0x72 || op == 0x84 { x64_or_rr(a, wide, dst, src); }
    else { x64_xor_rr(a, wide, dst, src); }
}

fn scalar_associative(op: u16) -> bool {
    op == 0x6A || op == 0x7C || op == 0x6C || op == 0x7E
        || (op >= 0x71 && op <= 0x73) || (op >= 0x83 && op <= 0x85)
}

fn scalar_const(ins: wdec::Instruction) -> u64 {
    if ins.opcode == 0x41 { return ins.a as u64; }
    return ins.u64_val;
}

fn scalar_arm(
    a: X64Asm&, m: const wdec::Module&, start: i64, end: i64,
    wide: bool, entry: i64, repeat: i64, reduction: u16,
) {
    var depth: i64 = 0;
    var ip = start;
    while ip < end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x10 {
            if ip + 1 == end || (ip + 2 == end && m.insns[ip + 1].opcode == reduction) {
                // Both the direct tail call and x OP self(y) can reuse
                // this frame. In the latter case fold x into the accumulator.
                if ip + 1 != end {
                    x64_pop(a, RCX);
                    scalar_binary(a, wide, reduction, RSI, RCX);
                }
                x64_mov_rr(a, wide, RDI, RAX);
                x64_jmp(a, repeat);
                return;
            }
            x64_push(a, RDI);
            if reduction != 0 { x64_push(a, RSI); }
            x64_mov_rr(a, wide, RDI, RAX);
            x64_call(a, entry);
            if reduction != 0 { x64_pop(a, RSI); }
            x64_pop(a, RDI);
        } else if op == 0x20 || op == 0x41 || op == 0x42 {
            if depth > 0 && op != 0x20 && ip + 1 < end {
                let next = m.insns[ip + 1].opcode;
                let val = scalar_const(ins);
                if !wide || ((val as! i32) as i64 as! u64) == val {
                    if next == 0x6A || next == 0x7C {
                        x64_add_ri(a, wide, RAX, val as! i32);
                        ip += 2;
                        continue;
                    }
                    if next == 0x6B || next == 0x7D {
                        x64_sub_ri(a, wide, RAX, val as! i32);
                        ip += 2;
                        continue;
                    }
                }
            }
            if depth > 0 { x64_push(a, RAX); }
            if op == 0x20 { x64_mov_rr(a, wide, RAX, RDI); }
            else if wide { x64_mov_ri64(a, RAX, ins.u64_val); }
            else { x64_mov_ri32(a, RAX, ins.a); }
            depth += 1;
        } else {
            x64_pop(a, RCX);
            scalar_binary(a, wide, op, RCX, RAX);
            x64_mov_rr(a, wide, RAX, RCX);
            depth -= 1;
        }
        ip += 1;
    }
    if reduction != 0 { scalar_binary(a, wide, reduction, RAX, RSI); }
    x64_ret(a);
}

fn x64_try_scalar(a: X64Asm&, m: const wdec::Module&, bi: i64) -> bool {
    let ty = m.subtypes[m.functions[bi]];
    let body = m.bodies[bi];
    if ty.len1 != 1 || ty.len2 != 1 || body.locals_len != 0 || body.insns_len < 9 { return false; }
    let kind = m.val_types[ty.start1].kind;
    if kind != m.val_types[ty.start2].kind { return false; }
    let wide = kind == wtype::ValKind.I64;
    if !wide && kind != wtype::ValKind.I32 { return false; }
    let begin = body.insns_start;
    let end = begin + body.insns_len - 2;
    let cmp = m.insns[begin + 2].opcode;
    let base: u16 = if wide { 0x51 } else { 0x46 };
    if m.insns[begin].opcode != 0x20 || m.insns[begin + 1].opcode != (if wide { 0x42 } else { 0x41 })
        || cmp < base || cmp > base + 9 || m.insns[begin + 3].opcode != 0x04
        || (m.insns[begin + 3].u64_val as! i64) != (if wide { -2 } else { -1 })
        || m.insns[end].opcode != 0x0B { return false; }
    var split: i64 = -1;
    var reduction: u16 = 0;
    var has_self_call = false;
    for ip in begin + 4..end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x05 { split = ip; }
        else if op == 0x10 {
            if (ins.a as i64) != (m.imported_funcs as i64) + bi { return false; }
            has_self_call = true;
            if ip + 2 <= end && (ip + 2 == end || m.insns[ip + 2].opcode == 0x05)
                && scalar_associative(m.insns[ip + 1].opcode) {
                reduction = m.insns[ip + 1].opcode;
            }
        } else if op != 0x20 && op != 0x41 && op != 0x42 && op != 0x6B && op != 0x7D && !scalar_associative(op) {
            return false;
        }
    }
    if split < 0 || !has_self_call { return false; }
    let entry = x64_new_label(a);
    let repeat = x64_new_label(a);
    let otherwise = x64_new_label(a);
    x64_mov_rm(a, wide, RDI, RSP, 8);
    if reduction != 0 { x64_push(a, RSI); }
    x64_call(a, entry);
    if reduction != 0 { x64_pop(a, RSI); }
    x64_mov_mr(a, true, RSP, 8, RAX);
    x64_ret(a);

    x64_bind(a, entry);
    if reduction == 0x6C || reduction == 0x7E { x64_mov_ri32(a, RSI, 1); }
    else if reduction == 0x71 || reduction == 0x83 { x64_mov_ri64(a, RSI, 0xFFFFFFFFFFFFFFFF); }
    else if reduction != 0 { x64_xor_rr(a, false, RSI, RSI); }
    x64_bind(a, repeat);
    let imm = scalar_const(m.insns[begin + 1]);
    if !wide || ((imm as! i32) as i64 as! u64) == imm {
        x64_cmp_ri(a, wide, RDI, imm as! i32);
    } else {
        x64_mov_ri64(a, RCX, imm);
        x64_cmp_rr(a, wide, RDI, RCX);
    }
    let inverse: u8[10] = [CC_NE, CC_E, CC_GE, CC_AE, CC_LE, CC_BE, CC_G, CC_A, CC_L, CC_B];
    x64_jcc(a, inverse[cmp - base], otherwise);
    scalar_arm(a, m, begin + 4, split, wide, entry, repeat, reduction);
    x64_bind(a, otherwise);
    scalar_arm(a, m, split + 1, end, wide, entry, repeat, reduction);
    return true;
}
