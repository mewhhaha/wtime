namespace waot;

import aot.a64_asm;
import decode.module;

// x22 points to the low word. Use memory lane loads/stores so replacement
// never needs to shuffle the other lanes, including NaN bit patterns.
fn a64_lane_op(a: A64Asm&, ins: wdec::Instruction) {
    let op = ins.opcode;
    if op <= 0xfd14 {
        let splat: u32[6] = [0x4e010c00,0x4e020c00,0x4e040c00,0x4e080c00,0x4e040c00,0x4e080c00];
        a64_pop_x22(a,0);
        a64_emit(a,splat[op-0xfd0f]);
        a64_sub_imm(a,true,22,22,16);
        a64_emit(a,0x3d8002c0); // str q0,[x22]
        return;
    }
    let lane = ins.a<<10;
    if op == 0xfd17 || op == 0xfd1a || (op >= 0xfd1c && (op&1) == 0) {
        let store: u32 = if op == 0xfd17 { 0x390002c0 } else if op == 0xfd1a { 0x790002c0 }
            else if op == 0xfd1c || op == 0xfd20 { 0xb90002c0 } else { 0xf90002c0 };
        a64_pop_x22(a,0);
        a64_emit(a,store|lane);
    } else {
        let load: u32 = if op == 0xfd15 { 0x39c002c0 } else if op == 0xfd16 { 0x394002c0 }
            else if op == 0xfd18 { 0x79c002c0 } else if op == 0xfd19 { 0x794002c0 }
            else if op == 0xfd1b || op == 0xfd1f { 0xb94002c0 } else { 0xf94002c0 };
        a64_emit(a,load|lane);
        a64_add_imm(a,true,22,22,8);
        a64_str64_uoff(a,0,22,0);
    }
}

// X22 grows down. Consume later operands first, leaving the first
// vector's slot in place for the result. V0, V1 and V2 follow Wasm order.
fn a64_vec_inputs(a: A64Asm&, count: i32) {
    if count == 3 { a64_emit(a,0x3cc106c2); } // ldr q2,[x22],#16
    if count >= 2 { a64_emit(a,0x3cc106c1); } // ldr q1,[x22],#16
    a64_emit(a,0x3dc002c0); // ldr q0,[x22]
}

fn a64_vec_compare(a: A64Asm&, sub: u16) {
    a64_vec_inputs(a,2);
    let fp = sub >= 65 && sub <= 76;
    let size: u32 = if fp { ((sub-65)/6) as u32 } else if sub >= 214 { 3 } else { ((sub-35)/10) as u32 };
    let kind = if fp { (sub-65)%6 } else if sub >= 214 { sub-214 } else { (sub-35)%10 };
    // CMGT/CMHI and CMGE/CMHS implement < and <= by reversing sources.
    let operands: u32[6] = [0x10000,0x10000,0x20,0x10000,0x20,0x10000];
    let cond = if !fp && sub < 65 && kind >= 2 { 2+(kind-2)/2 } else { kind };
    let mode: u32 = if !fp && sub < 65 && kind >= 2 && (kind&1) != 0 { 0x20000000 } else { 0 };
    let code: u32 = if fp {
        if cond < 2 { 0x4e20e400 } else if cond < 4 { 0x6ea0e400 } else { 0x6e20e400 }
    } else {
        if cond < 2 { 0x6e208c00 } else if cond < 4 { 0x4e203400 } else { 0x4e203c00 }
    };
    a64_emit(a,code|mode|(size<<22)|operands[cond]);
    if cond == 1 { a64_emit(a,0x6e205800); } // not
}

// The narrowing cases use signed sources even for unsigned destinations.
fn a64_vec_convert(a: A64Asm&, sub: u16) {
    a64_vec_inputs(a,1);
    let mode: u32 = if (sub&1) == 1 { 0x20000000 } else { 0 };
    if sub == 94 { a64_emit(a,0x0e616800); } // fcvtn
    else if sub == 95 { a64_emit(a,0x0e617800); } // fcvtl
    else if sub < 250 { a64_emit(a,0x4ea1b800|mode); } // fcvtzs/u
    else if sub < 252 { a64_emit(a,0x4e21d800|mode); } // scvtf/ucvtf
    else if sub < 254 {
        a64_emit(a,0x4ee1b800|mode); // saturate to i64 first
        a64_emit(a,0x0ea14800|mode); // sqxtn/uqxtn clears the high half
    } else {
        a64_emit(a,0x0f20a400|mode); // sshll/ushll
        a64_emit(a,0x4e61d800|mode);
    }
}

fn a64_vec_float(a: A64Asm&, sub: u16) {
    if sub < 224 {
        let kind = if sub <= 106 { sub-103 } else if sub == 122 { 2 } else if sub == 148 { 3 } else { sub-116 };
        let codes: u32[4] = [0x4ea18800,0x4e219800,0x4ea19800,0x4e218800]; // frintp/m/z/n
        a64_vec_inputs(a,1);
        a64_emit(a,codes[kind]|(if sub >= 116 { 0x00400000 } else { 0 }));
        return;
    }
    let kind = (sub-224)%12;
    let precision: u32 = if sub >= 236 { 0x00400000 } else { 0 };
    a64_vec_inputs(a,if kind < 4 { 1 } else { 2 });
    if kind >= 10 {
        // pmin and pmax retain the first input on equality and NaN.
        a64_emit(a,precision|(if kind == 10 { 0x6ea1e402 } else { 0x6ea0e422 }));
        a64_emit(a,0x6ea21c20); // bit v0.16b,v1.16b,v2.16b
    } else {
        let codes: u32[10] = [
            0x4ea0f800,0x6ea0f800,0,0x6ea1f800, // abs, neg, reserved, sqrt
            0x4e21d400,0x4ea1d400,0x6e21dc00,0x6e21fc00, // add, sub, mul, div
            0x4ea1f400,0x4e21f400 // min, max
        ];
        a64_emit(a,codes[kind]|precision);
    }
}

fn a64_vec_reduce(a: A64Asm&, sub: u16, size: u32) {
    if sub != 83 && (sub&31) == 4 {
        // Extract each sign bit from the highest byte of its lane.
        let width: u32 = (1 as u32)<<size;
        a64_mov_imm64(a,0,0);
        for i in 16/width {
            let at = ((i as u32)+1)*width-1;
            a64_emit(a,0x394002c1|(at<<10)); // ldrb w1,[x22,#at]
            a64_emit(a,0x53077c21); // lsr w1,w1,#7
            a64_emit(a,0x2a010000|((i as u32)<<10)); // orr w0,w0,w1,lsl #i
        }
    } else {
        a64_vec_inputs(a,1);
        if sub != 83 { a64_emit(a,0x4e209800|(size<<22)); } // cmeq #0
        a64_emit(a,0x6e30a800); // umaxv b0,v0.16b
        a64_emit(a,0x0e013c00); // umov w0,v0.b[0]
        a64_subs_rr(a,false,31,0,31);
        a64_cset(a,0,if sub == 83 { 1 } else { 0 });
    }
    a64_add_imm(a,true,22,22,8);
    a64_str64_uoff(a,0,22,0);
}

fn a64_vec_shift(a: A64Asm&, size: u32, kind: u16) {
    a64_pop_x22(a,0);
    a64_mov_imm64(a,1,((8 as u64)<<size)-1);
    a64_and(a,false,0,0,1);
    // SSHL and USHL interpret negative shifts as right shifts.
    if kind != 11 { a64_sub_rr(a,true,0,31,0); }
    a64_emit(a,0x4e000c01|((1 as u32)<<(16+size))); // dup v1
    a64_vec_inputs(a,1);
    a64_emit(a,(size<<22)|(if kind == 13 { 0x6e214400 } else { 0x4e214400 }));
}

// Widen before summing so each operation wraps only at its result width.
fn a64_vec_dot(a: A64Asm&, sub: u16) {
    a64_vec_inputs(a,if sub == 275 { 3 } else { 2 });
    let mode: u32 = if sub == 186 { 0x00400000 } else { 0 };
    a64_emit(a,0x0e21c003|mode); // smull v3
    a64_emit(a,0x4e21c000|mode); // smull2 v0
    if sub == 275 {
        a64_emit(a,0x4e602863); // saddlp v3.4s,v3.8h
        a64_emit(a,0x4e602800);
    }
    a64_emit(a,if sub == 274 { 0x4e60bc60 } else { 0x4ea0bc60 }); // addp
    if sub == 275 { a64_emit(a,0x4ea28400); }
}

fn a64_vec_int(a: A64Asm&, sub: u16, size: u32) -> bool {
    let kind = sub&31;
    let lane = size<<22;
    if sub == 124 || sub == 125 || sub == 126 || sub == 127 {
        a64_vec_inputs(a,1);
        let mode: u32 = if (sub&1) != 0 { 0x20000000 } else { 0 };
        a64_emit(a,0x4e202800|mode|(if sub >= 126 { 0x00400000 } else { 0 })); // saddlp/uaddlp
    } else if kind == 0 || kind == 1 || sub == 98 {
        a64_vec_inputs(a,1);
        a64_emit(a,lane|(if kind == 0 { 0x4e20b800 } else if kind == 1 { 0x6e20b800 } else { 0x4e205800 }));
    } else if kind == 5 || kind == 6 {
        a64_vec_inputs(a,2);
        let code: u32 = if kind == 5 { 0x0e214800 } else { 0x2e212800 }; // sqxtn/sqxtun
        a64_emit(a,code|lane);
        a64_emit(a,code|lane|0x40000020);
    } else if kind >= 7 && kind <= 10 {
        a64_vec_inputs(a,1);
        let half: u32 = if (kind&1) == 0 { 0x40000000 } else { 0 };
        let mode: u32 = if kind >= 9 { 0x20000000 } else { 0 };
        a64_emit(a,0x0f00a400|half|mode|((4 as u32)<<(size+16))); // sshll/ushll #0
    } else if kind >= 11 && kind <= 13 { a64_vec_shift(a,size,kind); }
    else if kind >= 28 {
        a64_vec_inputs(a,2);
        let half: u32 = if (kind&1) == 1 { 0x40000000 } else { 0 };
        let mode: u32 = if kind >= 30 { 0x20000000 } else { 0 };
        a64_emit(a,0x0e21c000|half|mode|((size-1)<<22)); // smull/umull
    } else if sub == 130 {
        a64_vec_inputs(a,2);
        a64_emit(a,0x6e61b400); // sqrdmulh
    } else if sub == 213 {
        // AdvSIMD has no two-lane 64-bit integer multiply.
        a64_pop_x22(a,0);
        a64_pop_x22(a,1);
        a64_ldr64_uoff(a,2,22,0);
        a64_ldr64_uoff(a,3,22,8);
        a64_mul(a,true,0,0,2);
        a64_mul(a,true,1,1,3);
        a64_emit(a,0x9e670000); // fmov d0,x0
        a64_emit(a,0x4e181c20); // mov v0.d[1],x1
    } else {
        let codes: u32[14] = [
            0x4e218400,0x4e210c00,0x6e210c00, // add, sqadd, uqadd
            0x6e218400,0x4e212c00,0x6e212c00, // sub, sqsub, uqsub
            0,0x4e219c00, // mul
            0x4e216c00,0x6e216c00,0x4e216400,0x6e216400, // smin, umin, smax, umax
            0,0x6e211400 // urhadd
        ];
        if kind < 14 || codes[kind-14] == 0 { return false; }
        a64_vec_inputs(a,2);
        a64_emit(a,codes[kind-14]|lane);
    }
    return true;
}

fn a64_vector(a: A64Asm&, ins: wdec::Instruction) -> bool {
    var sub: u16 = if ins.opcode >= 0xfd00 { ins.opcode-0xfd00 } else { 256+(ins.opcode-0xfa00) };
    // Use the interpreter's deterministic choices for relaxed operations.
    if sub >= 256 && sub <= 273 {
        let aliases: u16[18] = [14,248,249,252,253,261,262,263,264,82,82,82,82,232,233,244,245,130];
        sub = aliases[sub-256];
    }
    let size: u32 = if sub >= 96 && sub < 224 { ((sub-96)/32) as u32 } else { 0 };
    if sub == 83 || (sub >= 96 && sub < 224 && ((sub&31) == 3 || (sub&31) == 4)) {
        a64_vec_reduce(a,sub,size);
        return true;
    }
    if sub == 13 || sub == 14 {
        a64_vec_inputs(a,2);
        if sub == 13 {
            a64_mov_imm64(a,0,ins.u64_val);
            a64_mov_imm64(a,1,ins.u64_val2);
            a64_emit(a,0x9e670002);
            a64_emit(a,0x4e181c22);
            a64_emit(a,0x4e022000); // tbl v0.16b,{v0.16b,v1.16b},v2.16b
        } else { a64_emit(a,0x4e010000); } // tbl v0.16b,{v0.16b},v1.16b
    } else if sub >= 15 && sub <= 34 {
        a64_lane_op(a,ins);
        return true;
    } else if (sub >= 35 && sub <= 76) || (sub >= 214 && sub <= 219) {
        a64_vec_compare(a,sub);
    } else if sub >= 77 && sub <= 82 {
        let codes: u32[6] = [0x6e205800,0x4e211c00,0x4e611c00,0x4ea11c00,0x6e211c00,0x6ee21c20];
        a64_vec_inputs(a,if sub == 77 { 1 } else if sub == 82 { 3 } else { 2 });
        a64_emit(a,codes[sub-77]);
    } else if sub == 94 || sub == 95 || (sub >= 248 && sub <= 255) {
        a64_vec_convert(a,sub);
    } else if (sub >= 103 && sub <= 106) || sub == 116 || sub == 117 || sub == 122 || sub == 148 ||
        (sub >= 224 && sub <= 247 && sub != 226 && sub != 238) {
        a64_vec_float(a,sub);
    } else if sub == 186 || sub == 274 || sub == 275 {
        a64_vec_dot(a,sub);
    } else if sub >= 261 && sub <= 264 {
        // Two separate rounding steps, including on hosts with FMA.
        let precision: u32 = if sub >= 263 { 0x00400000 } else { 0 };
        a64_vec_inputs(a,3);
        a64_emit(a,0x6e21dc00|precision); // fmul
        if (sub&1) == 0 { a64_emit(a,0x6ea0f800|precision); } // fneg
        a64_emit(a,0x4e22d400|precision); // fadd
    } else if sub < 96 || sub >= 224 || !a64_vec_int(a,sub,size) { return false; }
    a64_emit(a,0x3d8002c0); // str q0,[x22]
    return true;
}
