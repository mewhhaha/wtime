namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_library;

// Use the ordinary register-call argument placement, but compute a small
// expression entirely in scratch registers. No frame, calls or relocations.
// The emitter also runs on unvalidated parallel metadata: check all indices
// and stack depths before use. The owner still validates the original body.
fn numeric_expression(a: X64Asm&, code: const wdec::Instruction[:], arity: i64,
                      fp: bool, wide: bool) -> i32 {
    let gp: u8[2] = [RAX, R11];
    let capacity: u8 = if fp { 4 } else { 2 };
    let literal: u16 = if fp { if wide { 0x44 } else { 0x43 } } else { if wide { 0x42 } else { 0x41 } };
    let base: u16 = if fp { if wide { 0xA0 } else { 0x92 } } else { if wide { 0x7C } else { 0x6A } };
    let cmp: u16 = if wide { 0x63 } else { 0x5D };
    let prefix: u8 = if wide { 0xF2 } else { 0xF3 };
    var top: u8 = 0;
    var peak: u8 = 0;
    var i: i64 = 0;
    while i < code.len-1 {
        let ins = code[i];
        let op = ins.opcode;
        i += 1;
        if op == 0x20 || op == literal {
            if top >= capacity { return 0; }
            var src = RAX;
            if op == 0x20 {
                if ins.a >= arity { return 0; }
                src = VS_FAST_ARGS[ins.a];
            } else {
                if !fp { src = gp[top]; }
                x64_mov_ri_opt(a, wide, src, if wide { ins.u64_val } else { ins.a as u64 });
            }
            if fp {
                if wide { x64_movq_xmm_gpr(a, top, src); }
                else { x64_movd_xmm_gpr(a, top, src); }
            } else if op == 0x20 { x64_mov_rr(a, wide, gp[top], src); }
            top += 1;
            if top > peak { peak = top; }
        } else if op == 0x22 || op == 0x21 {
            if top == 0 || ins.a >= arity { return 0; }
            let dst = VS_FAST_ARGS[ins.a];
            if !fp { x64_mov_rr(a, wide, dst, gp[top-1]); }
            else if wide { x64_movq_gpr_xmm(a, dst, top-1); }
            else { x64_movd_gpr_xmm(a, dst, top-1); }
            if op == 0x21 { top -= 1; }
        } else if fp && op >= cmp && op <= cmp+3 {
            if top != 4 || i >= code.len-1 || code[i].opcode != 0x1B { return 0; }
            // Ordered LT/LE masks make NaNs false. Bit selection preserves
            // both the original NaN payload and the sign of a selected zero.
            let k = op - cmp;
            let mask: u8 = if k == 0 || k == 2 { 2 } else { 3 };
            x64_sse_op(a, prefix, 0xC2, mask, mask ^ 1);
            a.code.push(if k < 2 { 1 } else { 2 });
            x64_bitselect(a, 0, 1, mask);
            top = 1;
            i += 1;
        } else if op >= base && op <= base+3 && top >= 2 {
            let k = op - base;
            if fp {
                let opcode: u8 = if k == 0 { 0x58 } else if k == 1 { 0x5C } else if k == 2 { 0x59 } else { 0x5E };
                x64_sse_op(a, prefix, opcode, top-2, top-1);
            } else if k == 0 { x64_add_rr(a, wide, RAX, R11); }
            else if k == 1 { x64_sub_rr(a, wide, RAX, R11); }
            else if k == 2 { x64_imul_rr(a, wide, RAX, R11); }
            else { return 0; } // integer division can trap
            top -= 1;
        } else { return 0; }
    }
    if top != 1 { return 0; }
    if fp {
        if wide { x64_movq_gpr_xmm(a, RAX, 0); }
        else { x64_movd_gpr_xmm(a, RAX, 0); }
    }
    // Same prospective floor as the checked register entry, including
    // the return PC, one function control frame and no additional locals.
    return 8 + 8 + 8*(arity as i32) + 16*(peak as i32);
}

fn numeric_plan(a: X64Asm&, m: const wdec::Module&, fidx: i64, ty: wtype::SubTypeRec,
                code: const wdec::Instruction[:]) {
    if code.len > 20 || a.outlining || a.numeric_code.len >= 1048576 { return; }
    let kind = m.val_types[ty.start2].kind;
    for i in ty.len1 {
        if m.val_types[ty.start1+i].kind != kind { return; }
    }
    let fp = kind == wtype::ValKind.F32 || kind == wtype::ValKind.F64;
    let wide = kind == wtype::ValKind.I64 || kind == wtype::ValKind.F64;
    let mark = a.code.len;
    let reserve = numeric_expression(a, code, ty.len1, fp, wide);
    let len = a.code.len - mark;
    if reserve > 0 && len <= 128 {
        if a.numeric_leaves.len == 0 { a.numeric_leaves.resize(wdec::mod_total_funcs(m), X64NumericLeaf {}); }
        a.numeric_leaves[fidx] = X64NumericLeaf {
            start: a.numeric_code.len as u32, len: len as u16, reserve: reserve as u16
        };
        a.numeric_code.append(a.code[mark..]);
    }
    a.code.resize(mark, 0);
}

fn numeric_inline(a: X64Asm&, fidx: i64, stack_trap: i64, budget: i64&, in_loop: bool) -> bool {
    if stack_trap < 0 || fidx >= a.numeric_leaves.len { return false; }
    let leaf = a.numeric_leaves[fidx];
    let size = leaf.len as i64;
    if size == 0 || (!in_loop && size > 64) || size+24 > budget { return false; }
    budget -= size+24;
    let needed = XL_STACK_MARGIN + (leaf.reserve as i32) + a.tail_args;
    x64_lea_disp(a,RAX,RSP,0-needed);
    x64_alu_rm(a,true,0x3B,RAX,R15,XL_FLOOR);
    x64_jcc(a,CC_B,stack_trap);
    let start = leaf.start as i64;
    a.code.append(a.numeric_code[start..start+size]);
    return true;
}
