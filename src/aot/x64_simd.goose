namespace waot;

import decode.module;
import aot.x64_asm;
import aot.x64_float;
import aot.store_calls;

fn x64_emit_mem_bounds(a: X64Asm&, is64: bool, offset: u64, width: u64, trap_lbl: i64, unaligned: i64 = -1) {
    // Expects base address in RAX; computes effective address in RAX, traps if out of bounds
    if !is64 {
        x64_mov_rr(a, false, RAX, RAX); // zero-extend 32 -> 64
    }
    if offset > 0 {
        x64_mov_ri64(a, RDX, offset);
        x64_add_rr(a, true, RAX, RDX);
        x64_jcc(a, CC_B, trap_lbl); // overflow check
    }
    if unaligned >= 0 && width > 1 {
        x64_mov_ri32(a,RDX,(width-1) as u32);
        x64_test_rr(a,false,RAX,RDX);
        x64_jcc(a,CC_NE,unaligned);
    }
    x64_mov_rr(a, true, RDX, RAX);
    x64_add_ri(a, true, RDX, width as! i32);
    x64_jcc(a, CC_B, trap_lbl);
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RDX, R15, a.mem0_len_slot); }
    else { x64_cmp_rr(a, true, RDX, R13); }
    x64_jcc(a, CC_A, trap_lbl);
}

// Two adjacent operand slots hold a transient v128, low half first in memory.
// Use unaligned SSE2 loads and stores because the Wasm stack is 8-byte aligned.
fn x64_vec_stack(a: X64Asm&, store: bool, xmm: u8, offset: i32) {
    x64_vector_move(a,store,xmm,RSP,offset);
}

fn x64_vec_binary(sub: u16) -> u8 {
    if sub == 101 { return 0x63; } // packsswb
    if sub == 102 { return 0x67; } // packuswb
    if sub == 133 { return 0x6b; } // packssdw
    if sub == 123 { return 0xe0; } // pavgb
    if sub == 155 { return 0xe3; } // pavgw
    if sub == 186 { return 0xf5; } // pmaddwd
    if sub == 78 { return 0xdb; } // pand
    if sub == 80 { return 0xeb; } // por
    if sub == 81 { return 0xef; } // pxor
    if sub == 110 { return 0xfc; } // paddb
    if sub == 111 { return 0xec; }
    if sub == 112 { return 0xdc; }
    if sub == 113 { return 0xf8; }
    if sub == 114 { return 0xe8; }
    if sub == 115 { return 0xd8; }
    if sub == 119 { return 0xda; } // pminub
    if sub == 121 { return 0xde; } // pmaxub
    if sub == 142 { return 0xfd; } // paddw
    if sub == 143 { return 0xed; }
    if sub == 144 { return 0xdd; }
    if sub == 145 { return 0xf9; }
    if sub == 146 { return 0xe9; }
    if sub == 147 { return 0xd9; }
    if sub == 149 { return 0xd5; } // pmullw
    if sub == 150 { return 0xea; } // pminsw
    if sub == 152 { return 0xee; } // pmaxsw
    if sub == 174 { return 0xfe; } // paddd
    if sub == 177 { return 0xfa; }
    if sub == 206 { return 0xd4; } // paddq
    if sub == 209 { return 0xfb; }
    return 0;
}

fn x64_vec_sse38_binary(sub: u16) -> u8 {
    if sub == 118 { return 0x38; } // pminsb
    if sub == 120 { return 0x3c; } // pmaxsb
    if sub == 134 { return 0x2b; } // packusdw
    if sub == 151 { return 0x3a; } // pminuw
    if sub == 153 { return 0x3e; } // pmaxuw
    if sub == 181 { return 0x40; } // pmulld
    if sub == 182 { return 0x39; } // pminsd
    if sub == 183 { return 0x3b; } // pminud
    if sub == 184 { return 0x3d; } // pmaxsd
    if sub == 185 { return 0x3f; } // pmaxud
    return 0;
}

fn x64_vector(a: X64Asm&, ins: wdec::Instruction, wide: bool, trap_lbl: i64, spectre: bool) -> bool {
    let sub = ins.opcode - 0xfd00;
    if sub == 12 {
        x64_mov_ri64(a, RAX, ins.u64_val2);
        x64_push(a, RAX);
        x64_mov_ri64(a, RAX, ins.u64_val);
        x64_push(a, RAX);
    } else if sub <= 11 || (sub >= 84 && sub <= 93) {
        vec_memory(a,ins,wide,trap_lbl,spectre);
    } else if sub == 13 || sub == 14 { vec_shuffle(a,ins); }
    else if sub <= 20 {
        let widths: i32[6] = [1,2,4,8,4,8];
        x64_pop(a,RAX);
        vec_splat(a,widths[sub-15]);
    } else if sub <= 34 {
        let widths: i32[14] = [1,1,1,2,2,2,4,4,8,8,4,4,8,8];
        let size = widths[sub-21];
        let off = (ins.a as i32)*size;
        if sub == 23 || sub == 26 || sub == 28 || sub == 30 || sub == 32 || sub == 34 {
            x64_pop(a,RAX);
            vec_write(a,size,RSP,off,RAX);
        } else {
            vec_read(a,size,RAX,RSP,off,sub == 21 || sub == 24);
            x64_add_ri(a,true,RSP,16);
            x64_push(a,RAX);
        }
    } else {
        if sub >= 35 && sub <= 76 { vec_compare(a,sub); return true; }
        if vec_float(a,sub) { return true; }
        let op = x64_vec_binary(sub);
        if op == 0 {
            let op38 = x64_vec_sse38_binary(sub);
            if op38 == 0 { return vec_integer(a,sub); }
            x64_vec_stack(a, false, 1, 0);
            x64_vec_stack(a, false, 0, 16);
            x64_add_ri(a, true, RSP, 16);
            x64_sse38_op(a, op38, 0, 1);
            x64_vec_stack(a, true, 0, 0);
            return true;
        }
        x64_vec_stack(a, false, 1, 0);
        x64_vec_stack(a, false, 0, 16);
        x64_add_ri(a, true, RSP, 16);
        x64_sse_op(a, 0x66, op, 0, 1);
        x64_vec_stack(a, true, 0, 0);
    }
    return true;
}

// Comparisons produce all ones or all zeros in each lane. SSE2 provides
// signed greater-than. Bias both inputs to compare unsigned lanes.
fn vec_compare(a: X64Asm&, sub: u16) {
    x64_vec_stack(a,false,0,16);
    x64_vec_stack(a,false,1,0);
    x64_add_ri(a,true,RSP,16);
    var dst: u8 = 0;
    if sub < 65 {
        let size = ((sub-35)/10) as u8;
        let pred = (sub-35)%10;
        if pred < 2 { x64_sse_op(a,0x66,0x74+size,0,1); }
        else {
            if (pred&1) != 0 {
                let masks: u64[3] = [0x8080808080808080,0x8000800080008000,0x8000000080000000];
                vec_pattern(a,2,masks[size]);
                x64_sse_op(a,0x66,0xef,0,2);
                x64_sse_op(a,0x66,0xef,1,2);
            }
            if pred <= 3 || pred >= 8 { dst = 1; }
            x64_sse_op(a,0x66,0x64+size,dst,1-dst);
        }
        if pred == 1 || pred >= 6 {
            x64_sse_op(a,0x66,0x76,2,2);
            x64_sse_op(a,0x66,0xef,dst,2);
        }
    } else {
        let pred = (sub-65)%6;
        if pred == 3 || pred == 5 { dst = 1; }
        let imm: u8[6] = [0,4,1,1,2,2];
        x64_sse_op(a,if sub >= 71 { 0x66 } else { 0 },0xc2,dst,1-dst);
        a.code.push(imm[pred]);
    }
    x64_vec_stack(a,true,dst,0);
}

fn vec_pattern(a: X64Asm&, dst: u8, pattern: u64) {
    x64_mov_ri64(a,RAX,pattern);
    x64_movq_xmm_gpr(a,dst,RAX);
    x64_sse_op(a,0x66,0x6c,dst,dst);
}

// CVTTPS2DQ returns INT_MIN on overflow. Flip those bits only for
// positive overflow, giving INT_MAX. The caller must mask NaNs separately.
fn vec_trunc_sat_signed(a: X64Asm&, x: u8, limit: u8) {
    x64_sse_op(a, 0, 0xc2, limit, x);
    a.code.push(2); // cmpleps 2^31 <= x
    x64_sse_op(a, 0xf3, 0x5b, x, x); // cvttps2dq
    x64_sse_op(a, 0x66, 0xef, x, limit); // pxor
}

fn x64_vec_trunc_sat_f32(a: X64Asm&, unsigned: bool, dst: u8, tmp: u8, limit: u8) {
    let half: u64 = 0x4f0000004f000000;
    x64_movdqu_rip(a, limit, x64_add_v128_rodata(a, half, half));
    if !unsigned {
        x64_sse_op(a, 0, 0x28, tmp, dst); // movaps
        x64_sse_op(a, 0, 0xc2, tmp, dst);
        a.code.push(7); // cmpordps
        // The ordered mask and conversion can execute independently.
        vec_trunc_sat_signed(a, dst, limit);
        x64_sse_op(a, 0x66, 0xdb, dst, tmp); // pand clears NaNs
        return;
    }
    // MAXPS selects its second operand for NaNs. Above 2^31 the direct
    // conversion supplies just the high bit. Subtracting 2^31 is exact
    // in the upper half of the u32 range, so convert the low bits there.
    x64_sse_op(a, 0, 0x57, tmp, tmp); // xorps
    x64_sse_op(a, 0, 0x5f, dst, tmp); // maxps
    x64_sse_op(a, 0, 0x28, tmp, dst); // movaps
    x64_sse_op(a, 0, 0x5c, tmp, limit); // subps
    x64_sse_op(a, 0xf3, 0x5b, dst, dst); // cvttps2dq
    vec_trunc_sat_signed(a, tmp, limit);
    x64_sse_op(a, 0x66, 0xef, limit, limit); // pxor
    x64_sse38_op(a, 0x3d, tmp, limit); // pmaxsd discards negative offsets
    x64_sse_op(a, 0x66, 0xeb, dst, tmp); // por
}

fn vec_float(a: X64Asm&, sub: u16) -> bool {
    if sub == 94 || sub == 95 {
        x64_vec_stack(a,false,0,0);
        x64_sse_op(a,if sub == 94 { 0x66 } else { 0 },0x5a,0,0);
        x64_vec_stack(a,true,0,0);
        return true;
    }
    if (sub >= 103 && sub <= 106) || sub == 116 || sub == 117 || sub == 122 || sub == 148 {
        let wide = sub >= 116;
        let mode = if !wide { sub-103 } else if sub == 122 { 2 } else if sub == 148 { 3 } else { sub-116 };
        let size: i32 = if wide { 8 } else { 4 };
        for j in 16/size {
            let at = (j as i32)*size;
            x64_mov_rm(a,wide,RAX,RSP,at);
            x64_fp_round(a,wide,mode);
            x64_mov_mr(a,wide,RSP,at,RAX);
        }
        return true;
    }
    if sub == 248 || sub == 249 {
        x64_vec_stack(a, false, 0, 0);
        x64_vec_trunc_sat_f32(a, sub == 249, 0, 1, 2);
        x64_vec_stack(a, true, 0, 0);
        return true;
    }
    if sub >= 250 {
        let wide = sub >= 252;
        let n: i64 = if wide { 2 } else { 4 };
        let size: i32 = if wide { 8 } else { 4 };
        if (sub&2) == 0 {
            for j in n {
                x64_mov_rm(a,wide,RAX,RSP,(j as i32)*size);
                x64_fp_to_int(a,(sub&1)+(if wide { 2 } else { 0 }),true,-1,-1);
                x64_mov_mr(a,false,RSP,(j*4) as i32,RAX);
            }
            if wide {
                x64_xor_rr(a,false,RAX,RAX);
                x64_mov_mr(a,true,RSP,8,RAX);
            }
        } else {
            // Widen in reverse order so a result cannot cover an input.
            for j in n {
                let i = (n-1-j) as i32;
                x64_mov_rm(a,false,RAX,RSP,i*4);
                x64_cvtsi2fp(a,(sub&1) != 0,wide,0,RAX);
                x64_movq_gpr_xmm(a,RAX,0);
                x64_mov_mr(a,wide,RSP,i*size,RAX);
            }
        }
        return true;
    }
    if sub < 224 || sub == 226 || sub == 238 { return false; }
    let wide = sub >= 236;
    let prefix: u8 = if wide { 0x66 } else { 0 };
    let op = (sub-224)%12;
    if op == 8 || op == 9 {
        // Wasm min/max distinguish signed zero and propagate NaN.
        let size: i32 = if wide { 8 } else { 4 };
        for j in 16/size {
            let at = (j as i32)*size;
            x64_mov_rm(a,wide,RAX,RSP,16+at);
            x64_mov_rm(a,wide,RCX,RSP,at);
            x64_fp_minmax(a,wide,op == 8);
            x64_mov_mr(a,wide,RSP,16+at,RAX);
        }
        x64_add_ri(a,true,RSP,16);
        return true;
    }
    x64_vec_stack(a,false,0,0);
    var dst: u8 = 0;
    if op <= 1 {
        let sign: u64 = if wide { 0x8000000000000000 } else { 0x8000000080000000 };
        vec_pattern(a,1,if op == 0 { ~sign } else { sign });
        x64_sse_op(a,0x66,if op == 0 { 0xdb } else { 0xef },0,1);
    } else if op == 3 { x64_sse_op(a,prefix,0x51,0,0); }
    else {
        x64_vec_stack(a,false,1,16);
        x64_add_ri(a,true,RSP,16);
        if op >= 10 {
            // For equal or unordered operands pmin/pmax keep the first
            // Wasm argument. SSE chooses its second source in that case.
            x64_sse_op(a,prefix,if op == 10 { 0x5d } else { 0x5f },0,1);
        } else {
            let codes: u8[4] = [0x58,0x5c,0x59,0x5e];
            x64_sse_op(a,prefix,codes[op-4],1,0);
            dst = 1;
        }
    }
    x64_vec_stack(a,true,dst,0);
    return true;
}

// Access exactly one lane. In particular a load at the end of linear
// memory must not touch the next lane, even when the result is splatted.
fn vec_read(a: X64Asm&, size: i32, reg: u8, base: u8, off: i32, signed: bool = false) {
    if size >= 4 {
        x64_mov_rm(a,size == 8,reg,base,off);
    } else {
        x64_rex(a,false,reg,0,base);
        a.code.push(0x0f);
        a.code.push((if signed { 0xbe } else { 0xb6 })+(size-1) as u8);
        x64_modrm_disp(a,reg,base,off);
    }
}

fn vec_write(a: X64Asm&, size: i32, base: u8, off: i32, reg: u8) {
    if size >= 4 { x64_mov_mr(a,size == 8,base,off,reg); }
    else {
        if size == 2 { a.code.push(0x66); }
        x64_rex_byte(a,false,reg,0,base);
        a.code.push(if size == 1 { 0x88 } else { 0x89 });
        x64_modrm_disp(a,reg,base,off);
    }
}

fn vec_splat(a: X64Asm&, width: i32) {
    x64_movq_xmm_gpr(a,0,RAX);
    if width == 1 { x64_sse_op(a,0x66,0x60,0,0); }
    if width <= 2 { x64_sse_op(a,0x66,0x61,0,0); }
    if width <= 4 { x64_sse_op(a,0x66,0x62,0,0); }
    x64_sse_op(a,0x66,0x6c,0,0);
    x64_sub_ri(a,true,RSP,16);
    x64_vec_stack(a,true,0,0);
}

// Interleave the selected half of XMM0 with its sign or zero extension.
fn vec_extend(a: X64Asm&, size: u8, high: bool, signed: bool) {
    x64_sse_op(a,0x66,0xef,1,1);
    if signed { x64_sse_op(a,0x66,0x64+size,1,0); }
    x64_sse_op(a,0x66,(if high { 0x68 } else { 0x60 })+size,0,1);
}

fn vec_memory(a: X64Asm&, ins: wdec::Instruction, wide: bool, trap: i64, spectre: bool) {
    let sub = ins.opcode-0xfd00;
    let lane = sub >= 84 && sub <= 91;
    let store = sub == 11 || (sub >= 88 && sub <= 91);
    var size: i32 = 16;
    if sub >= 1 && sub <= 6 { size = 8; }
    if sub >= 7 && sub <= 10 { size = 1 << (sub-7); }
    if lane { size = 1 << (sub%4); }
    if sub >= 92 { size = if sub == 92 { 4 } else { 8 }; }
    if lane || store { x64_mov_rm(a,true,RAX,RSP,16); }
    else { x64_pop(a,RAX); }
    x64_emit_mem_bounds(a,wide,ins.u64_val,size as u64,trap);
    if spectre { store_fence(a); }
    x64_add_rr(a,true,RAX,R12);
    if store {
        if lane {
            vec_read(a,size,RCX,RSP,(ins.aux as i32)*size);
            vec_write(a,size,RAX,0,RCX);
        } else {
            x64_vec_stack(a,false,0,0);
            x64_vector_move(a,true,0,RAX,0);
        }
        x64_add_ri(a,true,RSP,24);
        return;
    }
    if lane {
        vec_read(a,size,RCX,RAX,0);
        vec_write(a,size,RSP,(ins.aux as i32)*size,RCX);
        x64_vec_stack(a,false,0,0);
        x64_add_ri(a,true,RSP,8);
    } else {
        if sub == 0 { x64_vector_move(a,false,0,RAX,0); }
        else {
            vec_read(a,size,RAX,RAX,0);
            if sub >= 7 && sub <= 10 { vec_splat(a,size); return; }
            x64_movq_xmm_gpr(a,0,RAX);
            if sub <= 6 { vec_extend(a,((sub-1)/2) as u8,false,(sub&1) != 0); }
        }
        x64_sub_ri(a,true,RSP,16);
    }
    x64_vec_stack(a,true,0,0);
}

// In-register SSSE3 pshufb shuffle/swizzle for non-vreg stack fallback.
fn vec_shuffle(a: X64Asm&, ins: wdec::Instruction) {
    x64_vec_stack(a, false, 1, 0);
    x64_vec_stack(a, false, 0, 16);
    x64_add_ri(a, true, RSP, 16);
    if ins.opcode == 0xfd0d {
        var ma_lo: u64 = 0x8080808080808080;
        var ma_hi: u64 = 0x8080808080808080;
        var mb_lo: u64 = 0x8080808080808080;
        var mb_hi: u64 = 0x8080808080808080;
        var uses_a = false;
        var uses_b = false;
        for j in 16 {
            let word = if j < 8 { ins.u64_val } else { ins.u64_val2 };
            let idx = (word >> (8 * (j & 7))) & 31;
            let shift = 8 * (j & 7);
            let clr = ~((0xFF as u64) << shift);
            if idx < 16 {
                uses_a = true;
                if j < 8 { ma_lo = (ma_lo & clr) | (idx << shift); }
                else { ma_hi = (ma_hi & clr) | (idx << shift); }
            } else {
                uses_b = true;
                let bi = idx - 16;
                if j < 8 { mb_lo = (mb_lo & clr) | (bi << shift); }
                else { mb_hi = (mb_hi & clr) | (bi << shift); }
            }
        }
        if !uses_b {
            x64_sse38_rip(a, 0x00, 0, x64_add_v128_rodata(a, ma_lo, ma_hi));
            x64_vec_stack(a, true, 0, 0);
        } else if !uses_a {
            x64_sse38_rip(a, 0x00, 1, x64_add_v128_rodata(a, mb_lo, mb_hi));
            x64_vec_stack(a, true, 1, 0);
        } else {
            x64_sse38_rip(a, 0x00, 0, x64_add_v128_rodata(a, ma_lo, ma_hi));
            x64_sse38_rip(a, 0x00, 1, x64_add_v128_rodata(a, mb_lo, mb_hi));
            x64_sse_op(a, 0x66, 0xEB, 0, 1);
            x64_vec_stack(a, true, 0, 0);
        }
        return;
    }
    x64_sse_rip(a, 0xDC, 1, x64_add_v128_rodata(a, 0x7070707070707070, 0x7070707070707070));
    x64_sse38_op(a, 0x00, 0, 1);
    x64_vec_stack(a, true, 0, 0);
}

fn vec_reduce(a: X64Asm&, size: i32, mask: bool) {
    if mask {
        x64_vec_stack(a, false, 0, 0);
        x64_add_ri(a, true, RSP, 16);
        if size == 1 {
            x64_pmovmskb(a, RAX, 0);
        } else if size == 2 {
            x64_sse_op(a, 0x66, 0x63, 0, 0); // packsswb xmm0, xmm0
            x64_pmovmskb(a, RAX, 0);
            x64_alu_ri(a, false, 4, RAX, 0xFF);
        } else if size == 4 {
            x64_movmskps(a, RAX, 0);
        } else {
            x64_movmskpd(a, RAX, 0);
        }
        x64_push(a, RAX);
        return;
    }
    if size <= 4 {
        x64_vec_stack(a, false, 0, 0);
        x64_add_ri(a, true, RSP, 16);
        x64_sse_op(a, 0x66, 0xEF, 1, 1); // pxor xmm1, xmm1
        let cmp_op: u8 = if size == 1 { 0x74 } else if size == 2 { 0x75 } else { 0x76 };
        x64_sse_op(a, 0x66, cmp_op, 0, 1);
        x64_pmovmskb(a, RAX, 0);
        x64_test_rr(a, false, RAX, RAX);
        x64_setcc(a, CC_E, RAX);
        x64_movzx_r8(a, RAX, RAX);
        x64_push(a, RAX);
        return;
    }
    // i64x2.all_true: both 64-bit lanes nonzero
    x64_mov_rm(a, true, RAX, RSP, 0);
    x64_test_rr(a, true, RAX, RAX);
    x64_setcc(a, CC_NE, RAX);
    x64_mov_rm(a, true, RDX, RSP, 8);
    x64_test_rr(a, true, RDX, RDX);
    x64_setcc(a, CC_NE, RDX);
    x64_and_rr(a, false, RAX, RDX);
    x64_movzx_r8(a, RAX, RAX);
    x64_add_ri(a, true, RSP, 16);
    x64_push(a, RAX);
}

// x86 masks the count at 32 or 64 bits. Narrow shifts must first
// reduce it modulo the Wasm lane width, including for negative counts.
fn vec_shift(a: X64Asm&, size: i32, kind: u16) {
    x64_pop(a,RCX);
    x64_mov_ri32(a,RDX,(8*size-1) as u32);
    x64_and_rr(a,false,RCX,RDX);
    let modes: u8[3] = [4,7,5];
    for j in 16/size {
        let at = (j as i32)*size;
        vec_read(a,size,RAX,RSP,at,kind == 1);
        x64_shift_cl(a,size == 8,modes[kind],RAX);
        vec_write(a,size,RSP,at,RAX);
    }
}

// Read low lanes in reverse order and high lanes in forward order.
// The widened destination then overlaps only lanes already consumed.
fn vec_widen(a: X64Asm&, size: i32, high: bool, signed: bool, pair: bool) {
    if pair {
        x64_vec_stack(a, false, 0, 0);
        x64_sse_op(a, 0x66, 0x6F, 1, 0); // movdqa xmm1, xmm0
        let sh_op: u8 = if size == 1 { 0x71 } else { 0x72 };
        let sh_amt: u8 = if size == 1 { 8 } else { 16 };
        let r_ext: u8 = if signed { 4 } else { 2 }; // psra vs psrl
        x64_sse_shift_imm(a, sh_op, r_ext, 1, sh_amt);
        x64_sse_shift_imm(a, sh_op, 6, 0, sh_amt); // psll
        x64_sse_shift_imm(a, sh_op, r_ext, 0, sh_amt);
        x64_sse_op(a, 0x66, if size == 1 { 0xFD } else { 0xFE }, 0, 1); // paddw / paddd
        x64_vec_stack(a, true, 0, 0);
        return;
    }
    let count = 8/size;
    for j in count {
        let i = if high || pair { j as i32 } else { count-1-(j as i32) };
        let src = if pair { i*2*size } else { i*size+(if high { 8 } else { 0 }) };
        let dest = i*2*size+(if pair { 0 } else { 16 });
        vec_read(a,size,RAX,RSP,src,signed);
        vec_read(a,size,RDX,RSP,src+(if pair { size } else { 16 }),signed);
        if pair { x64_add_rr(a,false,RAX,RDX); }
        else {
            if signed && size == 4 {
                x64_movsx_r32(a,RAX,RAX);
                x64_movsx_r32(a,RDX,RDX);
            }
            x64_imul_rr(a,size == 4,RAX,RDX);
        }
        vec_write(a,2*size,RSP,dest,RAX);
    }
    if !pair { x64_add_ri(a,true,RSP,16); }
}

fn vec_negate(a: X64Asm&, size: i32, absolute: bool) {
    for j in 16/size {
        let at = (j as i32)*size;
        vec_read(a,size,RAX,RSP,at,true);
        x64_xor_rr(a,false,RDX,RDX);
        if absolute {
            x64_mov_rr(a,true,RDX,RAX);
            x64_shift_imm(a,size == 8,7,RDX,if size == 8 { 63 } else { 31 });
            x64_xor_rr(a,size == 8,RAX,RDX);
            x64_sub_rr(a,size == 8,RAX,RDX);
            vec_write(a,size,RSP,at,RAX);
        } else {
            x64_sub_rr(a,size == 8,RDX,RAX);
            vec_write(a,size,RSP,at,RDX);
        }
    }
}

fn vec_popcnt(a: X64Asm&) {
    // Count adjacent groups of 1, 2 and 4 bits within each byte.
    let masks: u64[3] = [0x5555555555555555,0x3333333333333333,0x0f0f0f0f0f0f0f0f];
    for j in 2 {
        let off = (8*j) as i32;
        x64_mov_rm(a,true,RAX,RSP,off);
        for mask,i in masks {
            x64_mov_ri64(a,RCX,mask);
            x64_mov_rr(a,true,RDX,RAX);
            x64_shift_imm(a,true,5,RDX,1<<i);
            x64_and_rr(a,true,RDX,RCX);
            x64_and_rr(a,true,RAX,RCX);
            x64_add_rr(a,true,RAX,RDX);
        }
        x64_mov_mr(a,true,RSP,off,RAX);
    }
}

fn vec_narrow_unsigned(a: X64Asm&) {
    // SSE2 lacks packusdw. Clamp signed dwords before packing the
    // low words. Keep both sources intact until the result is complete.
    x64_sub_ri(a,true,RSP,16);
    x64_xor_rr(a,false,RDX,RDX);
    x64_mov_ri32(a,RCX,65535);
    for j in 8 {
        let i = j as i32;
        x64_mov_rm(a,false,RAX,RSP,16+4*(i^4));
        x64_cmp_rr(a,false,RAX,RDX);
        a.code.append("\x0f\x4c\xc2"); // cmovl eax,edx
        x64_cmp_rr(a,false,RAX,RCX);
        a.code.append("\x0f\x4f\xc1"); // cmovg eax,ecx
        vec_write(a,2,RSP,2*i,RAX);
    }
    x64_vec_stack(a,false,0,0);
    x64_add_ri(a,true,RSP,32);
    x64_vec_stack(a,true,0,0);
}

fn vec_integer(a: X64Asm&, sub: u16) -> bool {
    if sub == 77 || sub == 79 || sub == 82 {
        x64_vec_stack(a,false,0,0);
        if sub == 77 {
            x64_sse_op(a,0x66,0x76,1,1);
            x64_sse_op(a,0x66,0xef,0,1);
        } else {
            x64_vec_stack(a,false,1,16);
            x64_add_ri(a,true,RSP,16);
            if sub == 82 {
                x64_vec_stack(a,false,2,16);
                x64_add_ri(a,true,RSP,16);
                x64_sse_op(a,0x66,0xdb,2,0);
            }
            x64_sse_op(a,0x66,0xdf,0,1);
            if sub == 82 { x64_sse_op(a,0x66,0xeb,0,2); }
        }
        x64_vec_stack(a,true,0,0);
        return true;
    }
    if sub == 83 {
        x64_pop(a,RAX);
        x64_pop(a,RDX);
        x64_or_rr(a,true,RAX,RDX);
        x64_setcc(a,CC_NE,RAX);
        x64_movzx_r8(a,RAX,RAX);
        x64_push(a,RAX);
        return true;
    }
    if sub < 96 || sub >= 224 { return false; }
    let group = ((sub-96)/32) as u8;
    let size: i32 = 1<<group;
    let op = sub%32;
    if op <= 1 { vec_negate(a,size,op == 0); }
    else if sub == 98 { vec_popcnt(a); }
    else if op == 3 || op == 4 { vec_reduce(a,size,op == 4); }
    else if sub == 134 { vec_narrow_unsigned(a); }
    else if op >= 7 && op <= 10 && group > 0 {
        x64_vec_stack(a,false,0,0);
        vec_extend(a,group-1,(op&1) == 0,op < 9);
        x64_vec_stack(a,true,0,0);
    } else if op >= 11 && op <= 13 { vec_shift(a,size,op-11); }
    else if sub >= 124 && sub <= 127 {
        vec_widen(a,if sub < 126 { 1 } else { 2 },false,(sub&1) == 0,true);
    } else if op >= 28 {
        vec_widen(a,size/2,(op&1) != 0,op < 30,false);
    } else if sub == 130 || sub == 181 || sub == 213 || (op >= 22 && op <= 25) ||
        sub == 218 || sub == 219 {
        let wide = size == 8;
        let signed = sub == 130 || (op&1) == 0;
        for j in 16/size {
            let at = (j as i32)*size;
            vec_read(a,size,RAX,RSP,16+at,signed);
            vec_read(a,size,RDX,RSP,at,signed);
            if sub == 130 {
                x64_imul_rr(a,false,RAX,RDX);
                x64_add_ri(a,false,RAX,0x4000);
                x64_shift_imm(a,false,7,RAX,15);
                // Only (-32768 * -32768) can exceed the signed maximum.
                x64_mov_ri32(a,RCX,32767);
                x64_cmp_rr(a,false,RAX,RCX);
                a.code.append("\x0f\x4f\xc1");
            } else if op == 21 { x64_imul_rr(a,wide,RAX,RDX); }
            else if wide {
                let cond: u8[6] = [CC_E,CC_NE,CC_L,CC_G,CC_LE,CC_GE];
                x64_cmp_rr(a,true,RAX,RDX);
                x64_setcc(a,cond[sub-214],RAX);
                x64_movzx_r8(a,RAX,RAX);
                a.code.append("\x48\xf7\xd8"); // neg rax
            } else {
                let cond: u8[4] = [CC_G,CC_A,CC_L,CC_B];
                x64_cmp_rr(a,false,RAX,RDX);
                a.code.push(0x0f);
                a.code.push(0x40+cond[op-22]);
                x64_modrm_reg(a,RAX,RDX);
            }
            vec_write(a,size,RSP,16+at,RAX);
        }
        x64_add_ri(a,true,RSP,16);
    } else { return false; }
    return true;
}

// Use deterministic, non-fused SSE2 operations for the choices allowed
// by relaxed SIMD. Truncation, swizzle, q15 and bit selection reuse the
// corresponding strict lowering.
fn vec_relaxed(a: X64Asm&, ins: wdec::Instruction) {
    let sub = ins.opcode-0xfa00;
    if sub == 0 { vec_shuffle(a,ins); }
    else if sub <= 4 {
        let ops: u16[4] = [248,249,252,253];
        let _ = vec_float(a,ops[sub-1]);
    } else if sub <= 8 {
        let wide = sub >= 7;
        let prefix: u8 = if wide { 0x66 } else { 0 };
        x64_vec_stack(a,false,0,32);
        x64_vec_stack(a,false,1,16);
        x64_vec_stack(a,false,2,0);
        x64_sse_op(a,prefix,0x59,0,1);
        if (sub&1) == 0 {
            vec_pattern(a,1,if wide { 0x8000000000000000 } else { 0x8000000080000000 });
            x64_sse_op(a,0x66,0xef,0,1);
        }
        x64_sse_op(a,prefix,0x58,0,2);
        x64_add_ri(a,true,RSP,32);
        x64_vec_stack(a,true,0,0);
    } else if sub <= 12 { let _ = vec_integer(a,82); }
    else if sub <= 16 {
        // Match the reference engine's deterministic NaN and signed zero policy.
        let ops: u16[4] = [232,233,244,245];
        let _ = vec_float(a,ops[sub-13]);
    } else if sub == 17 { let _ = vec_integer(a,130); }
    else {
        let add = sub == 19;
        let width: i32 = if add { 4 } else { 2 };
        let dest: i32 = if add { 32 } else { 16 };
        for j in 16/width {
            let at = (j as i32)*width;
            if add { x64_mov_rm(a,false,RCX,RSP,at); }
            else { x64_xor_rr(a,false,RCX,RCX); }
            for k in width {
                let pos = dest+at+(k as i32);
                vec_read(a,1,RAX,RSP,pos,true);
                vec_read(a,1,RDX,RSP,pos-16,true);
                x64_imul_rr(a,false,RAX,RDX);
                x64_add_rr(a,false,RCX,RAX);
            }
            vec_write(a,width,RSP,dest+at,RCX);
        }
        x64_add_ri(a,true,RSP,dest);
    }
}
