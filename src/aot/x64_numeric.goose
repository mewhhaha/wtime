namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_library;

// Replace unsigned i32 division by a constant other than zero or a
// power of two. Input and output use num, initially zero-extended.
// With scale = 2^(32+k), k = floor(log2 d), round scale/d up if
// m*d - scale <= 2^k. Then n*m/scale exceeds n/d by less than 1/d.
// Otherwise round down and use (n+1)*m. The discarded remainder is
// then below 2^k, so the extra unit covers the error even at UINT32_MAX.
fn x64_div_rem_u32_const(a: X64Asm&, num: u8, tmp: u8, d: u64, rem: bool) {
    var k: u32 = 0;
    while (d >> k) > 1 { k += 1; }
    let scale = (1 as u64) << (32+k);
    let floor = scale / d;
    let round_down = d - (scale - floor*d) > ((1 as u64) << k);
    let m = if round_down { floor } else { floor+1 };
    x64_mov_ri32(a, tmp, m as u32);
    // Increment in 64 bits so UINT32_MAX becomes 2^32.
    if round_down { x64_add_ri(a, true, num, 1); }
    let q = if rem { tmp } else { num };
    x64_imul_rr(a, true, q, if rem { num } else { tmp });
    // Restore the dividend independently while the high product is in flight.
    if rem && round_down { x64_sub_ri(a, false, num, 1); }
    x64_shift_imm(a, true, 5, q, (32+k) as u8);
    if rem {
        // Form q*d without another dependent multiply when possible.
        // For d = 2^s-1, n+q and q<<s can execute independently.
        if k >= 2 && k < 31 && (d & (d+1)) == 0 {
            x64_add_rr(a, false, num, q);
            x64_shift_imm(a, false, 4, q, (k+1) as u8);
        } else if d == 3 || d == 5 || d == 9 || d == 10 {
            x64_lea_sib_scale_w(a, false, q, q, q, if d == 3 { 1 } else if d == 9 { 3 } else { 2 });
            if d == 10 { x64_add_rr(a, false, q, q); }
        } else { x64_imul_rri(a, false, q, q, d as! i32); }
        x64_sub_rr(a, false, num, q);
    }
}

// For 2^k-1, a shift and subtraction shorten the dependency chain
// without using the multiply unit. Keep IMUL if preserving the original
// value would require allocating a register. Both forms wrap at 32 bits.
fn x64_mul_i32_const(a: X64Asm&, dst: u8, src: u8, factor: u32, scratch: u8) {
    if factor == 3 || factor == 5 || factor == 9 {
        x64_lea_sib_scale_w(a, false, dst, src, src, if factor == 3 { 1 } else if factor == 5 { 2 } else { 3 });
        return;
    }
    let original = if src == dst { scratch } else { src };
    if original != dst && factor >= 7 && factor <= 0x7FFFFFFF && (factor & (factor+1)) == 0 {
        var shift: u8 = 3;
        while (factor >> (shift as u32)) != 0 { shift += 1; }
        if dst == src { x64_mov_rr(a, false, scratch, src); }
        else { x64_mov_rr(a, false, dst, src); }
        x64_shift_imm(a, false, 4, dst, shift);
        x64_sub_rr(a, false, dst, original);
    } else { x64_imul_rri(a, false, dst, src, factor as! i32); }
}

fn numeric_float_opcode(k: u16) -> u8 {
    return if k == 0 { 0x58 } else if k == 1 { 0x5C } else if k == 2 { 0x59 } else { 0x5E };
}

fn numeric_float_op(a: X64Asm&, prefix: u8, k: u16, dst: u8, src: u8) {
    x64_sse_op(a, prefix, numeric_float_opcode(k), dst, src);
}

// Accept register-call arguments or an XMM-only inline site. Compute the
// expression entirely in scratch registers. No frame, calls or relocations.
// The emitter also runs on unvalidated parallel metadata: check all indices
// and stack depths before use. The owner still validates the original body.
fn numeric_expression(a: X64Asm&, code: const wdec::Instruction[:], arity: i64,
                      fp: bool, wide: bool, xmm_args: bool = false, pair: bool = false) -> i32 {
    let gp: u8[3] = [RAX, R11, RCX];
    let capacity: u8 = if fp { 4 } else if arity <= 2 { 3 } else { 2 };
    let literal: u16 = if fp { if wide { 0x44 } else { 0x43 } } else { if wide { 0x42 } else { 0x41 } };
    let base: u16 = if fp { if wide { 0xA0 } else { 0x92 } } else { if wide { 0x7C } else { 0x6A } };
    let cmp: u16 = if wide { 0x63 } else { 0x5D };
    let prefix: u8 = if pair { 0x66 } else if wide { 0xF2 } else { 0xF3 };
    var top: u8 = 0;
    var peak: u8 = 0;
    var i: i64 = 0;
    while i < code.len-1 {
        let ins = code[i];
        let op = ins.opcode;
        i += 1;
        // A fused immediate still contributes to the checked stack peak.
        // RCX is scratch only when there is no third parameter and top <= 2.
        if !fp && op == literal && top > 0 && i < code.len-1 {
            let next = code[i].opcode;
            let num = gp[top-1];
            let sh_base: u16 = if wide { 0x86 } else { 0x74 };
            if next >= sh_base && next <= sh_base + 4 {
                let mask: u8 = if wide { 63 } else { 31 };
                let cnt = ((if wide { ins.u64_val } else { ins.a as u64 }) as! u8) & mask;
                let sub = next - sh_base;
                if cnt != 0 {
                    if sub == 0 { x64_shift_imm(a, wide, 4, num, cnt); }
                    else if sub == 1 { x64_shift_imm(a, wide, 7, num, cnt); }
                    else if sub == 2 { x64_shift_imm(a, wide, 5, num, cnt); }
                    else if a.isa >= 3 {
                        let rcnt: u8 = if sub == 3 { (if wide { 64 } else { 32 }) - cnt } else { cnt };
                        x64_vex_rrr(a, 3, 3, wide, 0xF0, num, 0, num);
                        a.code.push(rcnt);
                    } else {
                        x64_shift_imm(a, wide, if sub == 3 { 0 } else { 1 }, num, cnt);
                    }
                } else if !wide {
                    x64_mov_rr(a, false, num, num);
                }
                if top+1 > peak { peak = top+1; }
                i += 1;
                continue;
            }
            if !wide {
                let div = (next == 0x6E || next == 0x70) && arity <= 2 && num != RCX &&
                          ins.a != 0 && (ins.a & (ins.a-1)) != 0;
                if next == 0x6C || div {
                    if div { x64_div_rem_u32_const(a, num, RCX, ins.a as u64, next == 0x70); }
                    else { x64_mul_i32_const(a, num, num, ins.a, if arity <= 2 && num != RCX { RCX } else { num }); }
                    if top+1 > peak { peak = top+1; }
                    i += 1;
                    continue;
                }
            }
        }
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
                if xmm_args && op == 0x20 { x64_sse_op(a, 0x66, 0x6F, top, 4 + (ins.a as u8)); }
                else if wide {
                    x64_movq_xmm_gpr(a, top, src);
                    if pair { x64_sse_op(a, 0x66, 0x14, top, top); }
                } else { x64_movd_xmm_gpr(a, top, src); }
            } else if op == 0x20 { x64_mov_rr(a, wide, gp[top], src); }
            top += 1;
            if top > peak { peak = top; }
        } else if op == 0x22 || op == 0x21 {
            if top == 0 || ins.a >= arity { return 0; }
            let dst = VS_FAST_ARGS[ins.a];
            if !fp { x64_mov_rr(a, wide, dst, gp[top-1]); }
            else if xmm_args { x64_sse_op(a, 0x66, 0x6F, 4 + (ins.a as u8), top-1); }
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
        } else if !fp && (op == base+7 || op == base+8 || op == base+9) && top >= 2 {
            let lhs = gp[top-2];
            let rhs = gp[top-1];
            if op == base+7 { x64_alu_rr(a, wide, 0x21, lhs, rhs); }
            else if op == base+8 { x64_alu_rr(a, wide, 0x09, lhs, rhs); }
            else { x64_xor_rr(a, wide, lhs, rhs); }
            top -= 1;
        } else if op >= base && op <= base+3 && top >= 2 {
            let k = op - base;
            if fp {
                numeric_float_op(a, prefix, k, top-2, top-1);
            } else if k == 0 { x64_add_rr(a, wide, gp[top-2], gp[top-1]); }
            else if k == 1 { x64_sub_rr(a, wide, gp[top-2], gp[top-1]); }
            else if k == 2 { x64_imul_rr(a, wide, gp[top-2], gp[top-1]); }
            else { return 0; } // integer division can trap
            top -= 1;
        } else { return 0; }
    }
    if top != 1 { return 0; }
    if fp && !xmm_args {
        if wide { x64_movq_gpr_xmm(a, RAX, 0); }
        else { x64_movd_gpr_xmm(a, RAX, 0); }
    }
    // Same prospective floor as the checked register entry, including
    // the return PC, one function control frame and no additional locals.
    return 8 + 8 + 8*(arity as i32) + 16*(peak as i32);
}

// Two squares followed by an ordered sum can consume a packed argument
// without unpacking either input. Check the original operand order.
fn numeric_sum_squares(code: const wdec::Instruction[:]) -> bool {
    if code.len != 8 || code[6].opcode != 0xA0 { return false; }
    for i in 0..2 {
        let j = 3*i;
        if code[j].opcode != 0x20 || code[j].a != i || code[j+1].opcode != 0x20 ||
            code[j+1].a != i || code[j+2].opcode != 0xA2 { return false; }
    }
    return true;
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
    // A straight-line integer leaf can trap (e.g. divide), yet still
    // preserve every XMM register on return. Record that independently
    // of whether the leaf fits the inline instruction set.
    if !fp {
        for ins in code {
            let op = ins.opcode;
            if op != 0x0B && !(op >= 0x20 && op <= 0x22) && op != 0x41 && op != 0x42 &&
                !(op >= 0x45 && op <= 0x5A) && !(op >= 0x67 && op <= 0x8A) { return; }
        }
        if a.numeric_leaves.len == 0 { a.numeric_leaves.resize(wdec::mod_total_funcs(m), X64NumericLeaf {}); }
        a.numeric_leaves[fidx].preserves_high_xmm = true;
    }
    let mark = a.code.len;
    let reserve = numeric_expression(a, code, ty.len1, fp, wide);
    let len = a.code.len - mark;
    if reserve > 0 && len <= 128 {
        if a.numeric_leaves.len == 0 { a.numeric_leaves.resize(wdec::mod_total_funcs(m), X64NumericLeaf {}); }
        let start = a.numeric_code.len;
        a.numeric_code.append(a.code[mark..]);
        // Keep the inline forms available even when a parallel worker only has
        // the caller's body. XMM4..6 hold parameters, XMM0 the result.
        if fp {
            a.code.resize(mark, 0);
            numeric_expression(a, code, ty.len1, fp, wide, true);
            a.numeric_code.append(a.code[mark..]);
        }
        let pair_start = a.numeric_code.len;
        if fp && wide {
            a.code.resize(mark, 0);
            numeric_expression(a, code, ty.len1, fp, wide, true, true);
            // A zero length disables pairing for oversized templates.
            if a.code.len-mark <= 255 { a.numeric_code.append(a.code[mark..]); }
        }
        // Match x >= lo ? x : lo followed by x <= hi ? x : hi.
        // Include both select operands and the write back to parameter 0.
        var clamp = fp && wide && ty.len1 == 3 && code.len == 13;
        if clamp {
            for i in 0..2 {
                let j = 6*i;
                if code[j].opcode != (if i == 0 { 0x20 } else { 0x22 }) || code[j].a != 0 ||
                    code[j+1].opcode != 0x20 || code[j+1].a != i+1 ||
                    code[j+2].opcode != 0x20 || code[j+2].a != 0 ||
                    code[j+3].opcode != 0x20 || code[j+3].a != i+1 ||
                    code[j+4].opcode != (if i == 0 { 0x66 } else { 0x65 }) ||
                    code[j+5].opcode != 0x1B { clamp = false; break; }
            }
        }
        a.numeric_leaves[fidx] = X64NumericLeaf {
            start: start as u32, len: len as u16, reserve: reserve as u16,
            xmm_len: (pair_start-start-len) as u16,
            pair_len: (a.numeric_code.len-pair_start) as u8,
            clamp_f64: clamp,
            sum_squares: fp && wide && ty.len1 == 2 && numeric_sum_squares(code),
            preserves_high_xmm: true
        };
    }
    a.code.resize(mark, 0);
}

fn numeric_can_inline(a: const X64Asm&, fidx: i64, stack_trap: i64, budget: i64, in_loop: bool) -> bool {
    if stack_trap < 0 || fidx >= a.numeric_leaves.len { return false; }
    let size = a.numeric_leaves[fidx].len as i64;
    return size > 0 && (in_loop || size <= 64) && size+24 <= budget;
}

fn numeric_stack_check(a: X64Asm&, leaf: X64NumericLeaf, stack_trap: i64) {
    let needed = XL_STACK_MARGIN + (leaf.reserve as i32) + a.tail_args;
    x64_lea_disp(a,RAX,RSP,0-needed);
    x64_alu_rm(a,true,0x3B,RAX,R15,XL_FLOOR);
    x64_jcc(a,CC_B,stack_trap);
}
