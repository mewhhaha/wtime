namespace waot;

import aot.a64_asm;

// Wasm's rounding operations specify their mode independently of FPCR.
// FCMP sets NZCV to 0011 on an unordered comparison. MI, GT, LS and GE
// all reject unordered operands, while NE accepts them.
fn a64_float(a: A64Asm&, op: u16) {
    let compare = op < 0x8b;
    let double = if compare { op >= 0x61 } else { op >= 0x99 };
    let kind = if compare { op-(if double { 0x61 } else { 0x5b }) }
        else { op-(if double { 0x99 } else { 0x8b }) };
    let precision: u32 = if double { 0x00400000 } else { 0 };
    if compare || kind >= 7 { a64_pop_x22(a,1); }
    a64_pop_x22(a,0);
    if !compare && kind == 13 {
        // Copy the sign bit without quieting a signaling NaN.
        a64_mov_imm64(a,2,if double { 0x8000000000000000 } else { 0x80000000 });
        a64_eor(a,double,1,1,0);
        a64_and(a,double,1,1,2);
        a64_eor(a,double,0,0,1);
    } else {
        let move: u32 = if double { 0x9e670000 } else { 0x1e270000 };
        a64_emit(a,move);
        if compare || kind >= 7 { a64_emit(a,move|0x21); }
        if compare {
            let conditions: u32[6] = [0,1,4,12,9,10];
            a64_emit(a,0x1e212000|precision);
            a64_cset(a,0,conditions[kind]);
        } else {
            // fabs, fneg, frintp/m/z/n, fsqrt, fadd/sub/mul/div, fmin/max
            let codes: u32[13] = [
                0x1e20c000,0x1e214000,0x1e24c000,0x1e254000,0x1e25c000,
                0x1e244000,0x1e21c000,0x1e212800,0x1e213800,0x1e210800,
                0x1e211800,0x1e215800,0x1e214800
            ];
            a64_emit(a,codes[kind]|precision);
            a64_emit(a,if double { 0x9e660000 } else { 0x1e260000 });
        }
    }
    a64_push_x22(a,0);
}

// FCVTZS/U saturates out-of-range values and maps NaN to zero. For
// trapping conversions isolate the instruction's invalid-operation bit
// from sticky flags set by earlier guest or host operations.
fn a64_truncate(a: A64Asm&, op: u16) {
    let saturate = op >= 0xfc00;
    let form = if saturate { op-0xfc00 } else if op >= 0xae { op-0xae+4 } else { op-0xa8 };
    let double = (form&2) != 0;
    let precision: u32 = if double { 0x00400000 } else { 0 };
    let width: u32 = if form >= 4 { 0x80000000 } else { 0 };
    a64_pop_x22(a,0);
    a64_emit(a,if double { 0x9e670000 } else { 0x1e270000 });
    if !saturate {
        a64_emit(a,0xd53b4422); // mrs x2,fpsr
        a64_emit(a,0xd51b443f); // msr fpsr,xzr
    }
    a64_emit(a,0x1e380000|width|precision|(((form as u32)&1)<<16));
    if !saturate {
        let valid = a64_new_label(a);
        a64_emit(a,0xd53b4421); // mrs x1,fpsr
        a64_emit(a,0xd51b4422); // msr fpsr,x2
        a64_emit(a,0xf240003f); // tst x1,#1
        a64_bcond(a,0,valid);
        a64_emit(a,0x1e202000|precision); // fcmp s0,s0 or d0,d0
        a64_bcond(a,6,a.traps[7]); // VS for NaN
        a64_b(a,a.traps[6]);
        a64_bind(a,valid);
    }
    a64_push_x22(a,0);
}

fn a64_integer_unary(a: A64Asm&, op: u16) {
    a64_pop_x22(a,0);
    if op == 0x69 || op == 0x7b {
        a64_emit(a,if op == 0x69 { 0x1e270000 } else { 0x9e670000 });
        a64_emit(a,0x0e205800); // cnt v0.8b,v0.8b
        a64_emit(a,0x0e31b800); // addv b0,v0.8b
        a64_emit(a,0x0e013c00); // umov w0,v0.b[0]
    } else {
        let codes: u32[5] = [0x13001c00,0x13003c00,0x93401c00,0x93403c00,0x93407c00];
        a64_emit(a,codes[op-0xc0]);
    }
    a64_push_x22(a,0);
}
