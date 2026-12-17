namespace waot;

import aot.x64_asm;

// All helpers consume and produce raw scalar bits in RAX. Use the x64
// baseline (SSE2) even on hosts without roundss/roundsd.
fn x64_fp_round(a: X64Asm&, wide: bool, mode: u16) {
    // mode: ceil, floor, trunc, nearest. Split off the sign to preserve
    // negative zero, then round the magnitude by masking fraction bits.
    let frac: u8 = if wide { 52 } else { 23 };
    let bias: i32 = if wide { 1023 } else { 127 };
    let sign: u64 = if wide { 0x8000000000000000 } else { 0x80000000 };
    let one: u64 = (bias as u64) << frac;
    let small = x64_new_label(a);
    let done = x64_new_label(a);
    let large = x64_new_label(a);
    x64_mov_ri64(a,RDX,sign);
    x64_and_rr(a,wide,RDX,RAX);
    x64_xor_rr(a,wide,RAX,RDX);
    x64_mov_rr(a,wide,RCX,RAX);
    x64_shift_imm(a,wide,5,RCX,frac);
    x64_cmp_ri(a,false,RCX,bias);
    x64_jcc(a,CC_B,small);
    x64_cmp_ri(a,false,RCX,bias+(frac as i32));
    x64_jcc(a,CC_AE,large);

    // Vector callers keep live scalar locals in R8 and R9 across lanes.
    // Use only the virtual stack allocator’s scratch registers.
    // ECX = discarded bits (1..frac). Adding the mask rounds up.
    x64_mov_ri32(a,RDI,(bias as u32)+frac);
    x64_sub_rr(a,false,RDI,RCX);
    x64_mov_rr(a,false,RCX,RDI);
    x64_mov_ri32(a,RDI,1);
    x64_shift_cl(a,wide,4,RDI);
    x64_sub_ri(a,wide,RDI,1);
    if mode < 2 {
        let skip = x64_new_label(a);
        x64_test_rr(a,wide,RDX,RDX);
        x64_jcc(a,if mode == 0 { CC_NE } else { CC_E },skip);
        x64_add_rr(a,wide,RAX,RDI);
        x64_bind(a,skip);
    } else if mode == 3 {
        // Add half a unit minus one, plus the retained low bit for
        // ties to even. The implicit leading bit is odd for exponent 0.
        x64_mov_rr(a,wide,R11,RAX);
        x64_shift_cl(a,wide,5,R11);
        x64_mov_ri32(a,RCX,1);
        x64_and_rr(a,false,R11,RCX);
        x64_mov_rr(a,wide,RCX,RDI);
        x64_shift_imm(a,wide,5,RCX,1);
        x64_add_rr(a,wide,RAX,RCX);
        x64_add_rr(a,wide,RAX,R11);
    }
    x64_mov_ri64(a,RCX,0xffffffffffffffff);
    x64_xor_rr(a,wide,RDI,RCX);
    x64_and_rr(a,wide,RAX,RDI);
    x64_jmp(a,done);

    x64_bind(a,small);
    let zero = x64_new_label(a);
    if mode < 2 {
        x64_test_rr(a,wide,RAX,RAX);
        x64_jcc(a,CC_E,zero);
        x64_test_rr(a,wide,RDX,RDX);
        x64_jcc(a,if mode == 0 { CC_NE } else { CC_E },zero);
    } else if mode == 3 {
        x64_mov_ri64(a,RCX,((bias-1) as u64)<<frac);
        x64_cmp_rr(a,wide,RAX,RCX);
        x64_jcc(a,CC_BE,zero);
    }
    if mode != 2 {
        x64_mov_ri64(a,RAX,one);
        x64_jmp(a,done);
    }
    x64_bind(a,zero);
    x64_xor_rr(a,false,RAX,RAX);
    x64_jmp(a,done);

    x64_bind(a,large);
    // All finite values here are integral. Quiet signaling NaNs.
    x64_mov_ri64(a,RCX,((2*bias+1) as u64)<<frac);
    x64_cmp_rr(a,wide,RAX,RCX);
    x64_jcc(a,CC_BE,done);
    x64_mov_ri64(a,RCX,(1 as u64)<<(frac-1));
    x64_or_rr(a,wide,RAX,RCX);
    x64_bind(a,done);
    x64_or_rr(a,wide,RAX,RDX);
}

// MINSS/MAXSS select the second operand on equality or unordered inputs.
// Wasm requires a deterministic zero sign and a quiet NaN in those cases.
fn x64_fp_minmax(a: X64Asm&, wide: bool, min_: bool) {
    let nan = x64_new_label(a);
    let equal = x64_new_label(a);
    let done = x64_new_label(a);
    x64_movq_xmm_gpr(a,0,RAX);
    x64_movq_xmm_gpr(a,1,RCX);
    if wide { x64_ucomisd(a,0,1); } else { x64_ucomiss(a,0,1); }
    x64_jcc(a,CC_P,nan);
    x64_jcc(a,CC_E,equal);
    x64_jcc(a,if min_ { CC_B } else { CC_A },done);
    x64_mov_rr(a,wide,RAX,RCX);
    x64_jmp(a,done);
    x64_bind(a,equal);
    if min_ { x64_or_rr(a,wide,RAX,RCX); } else { x64_and_rr(a,wide,RAX,RCX); }
    x64_jmp(a,done);
    x64_bind(a,nan);
    x64_mov_ri64(a,RAX,if wide { 0x7ff8000000000000 } else { 0x7fc00000 });
    x64_bind(a,done);
}

fn x64_fp_limit(a: X64Asm&, bits: u64) {
    x64_mov_ri64(a,RCX,bits);
    x64_movq_xmm_gpr(a,1,RCX);
    x64_ucomisd(a,0,1);
}

// The eight saturating opcodes follow the same order as the trapping
// conversions. Widen f32 exactly so both use identical range checks.
fn x64_fp_to_int(a: X64Asm&, kind: u16, saturate: bool, overflow: i64, invalid: i64) {
    let wide = kind >= 4;
    let unsigned = (kind&1) != 0;
    let upper: u64 = if wide { 0x43e0000000000000 } else { 0x41e0000000000000 };
    let lower: u64 = if wide { 0xc3e0000000000000 } else { 0xc1e0000000200000 };
    let high_bit: u64 = if wide { 0x8000000000000000 } else { 0x80000000 };
    let nan = if saturate { x64_new_label(a) } else { invalid };
    let low = if saturate { x64_new_label(a) } else { overflow };
    let high = if saturate { x64_new_label(a) } else { overflow };
    let done = x64_new_label(a);
    x64_movq_xmm_gpr(a,0,RAX);
    if (kind&2) == 0 { x64_sse_op(a,0xf3,0x5a,0,0); }
    // Values in (-1,0) truncate to unsigned zero. For signed i32 the
    // lower exclusive bound is MIN-1. f64 cannot represent MIN-1 for i64.
    x64_fp_limit(a,if unsigned { 0xbff0000000000000 } else { lower });
    x64_jcc(a,CC_P,nan);
    x64_jcc(a,if wide && !unsigned { CC_B } else { CC_BE },low);
    x64_fp_limit(a,if unsigned { upper+0x10000000000000 } else { upper });
    x64_jcc(a,CC_AE,high);
    if wide && unsigned {
        let direct = x64_new_label(a);
        x64_fp_limit(a,upper);
        x64_jcc(a,CC_B,direct);
        x64_sse_op(a,0xf2,0x5c,0,1);
        x64_cvttfp2si(a,true,true,RAX,0);
        x64_mov_ri64(a,RCX,high_bit);
        x64_or_rr(a,true,RAX,RCX);
        x64_jmp(a,done);
        x64_bind(a,direct);
    }
    x64_cvttfp2si(a,wide || unsigned,true,RAX,0);
    if saturate {
        x64_jmp(a,done);
        x64_bind(a,high);
        x64_mov_ri64(a,RAX,if unsigned { high_bit|(high_bit-1) } else { high_bit-1 });
        x64_jmp(a,done);
        x64_bind(a,low);
        if !unsigned {
            x64_mov_ri64(a,RAX,high_bit);
            x64_jmp(a,done);
        }
        x64_bind(a,nan);
        x64_xor_rr(a,false,RAX,RAX);
    }
    x64_bind(a,done);
}

fn x64_u64_to_fp(a: X64Asm&, wide: bool) {
    let direct = x64_new_label(a);
    let done = x64_new_label(a);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_GE,direct);
    // Shift with a sticky low bit to retain tie direction, then double
    // in the target precision. Avoid a second rounding for f32.
    x64_mov_rr(a,false,RCX,RAX);
    x64_mov_ri32(a,RDX,1);
    x64_and_rr(a,false,RCX,RDX);
    x64_shift_imm(a,true,5,RAX,1);
    x64_or_rr(a,true,RAX,RCX);
    x64_cvtsi2fp(a,true,wide,0,RAX);
    x64_sse_op(a,if wide { 0xf2 } else { 0xf3 },0x58,0,0);
    x64_jmp(a,done);
    x64_bind(a,direct);
    x64_cvtsi2fp(a,true,wide,0,RAX);
    x64_bind(a,done);
    x64_movq_gpr_xmm(a,RAX,0);
}
