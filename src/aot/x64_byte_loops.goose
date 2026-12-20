namespace waot;

import std;
import binary;
import decode.module;
import aot.x64_asm;
import aot.x64_vreg;
import aot.x64_sparse;

// Leave the scalar loop intact. At the header consume a prefix of full
// vectors only when all accesses are non-wrapping and in memory zero.
// The last scalar iteration also materializes the final temporary locals.
struct ByteLoop {
    cursor: u32,
    limit: u32,
    sum: u32 = 0,
    src: u32 = 0,
    dst: u32 = 0,
    multiplier: u32 = 0,
}

fn byte_op(ins: const wdec::Instruction&, op: u16, arg: u32) -> bool {
    return ins.opcode == op && ins.a == arg;
}

fn byte_address(code: const wdec::Instruction[:], pos: i64&, cursor: u32, op: u16) -> i64 {
    if pos+1 >= code.len || !byte_op(code[pos],0x20,cursor) { return -1; }
    pos += 1;
    var off: i64 = 0;
    if pos+2 < code.len && code[pos].opcode == 0x41 && code[pos+1].opcode == 0x6a {
        off = code[pos].a;
        pos += 2;
    }
    if op != 0 {
        if code[pos].opcode != op || code[pos].b != 0 || code[pos].u64_val > 0x7fffffff { return -1; }
        off += code[pos].u64_val as i64;
        pos += 1;
    }
    return if off <= 0x7fffffff { off } else { -1 };
}

fn byte_sum_plan(code: const wdec::Instruction[:], pos: i64&, plan: ByteLoop&) -> bool {
    if code[pos].opcode != 0x20 { return false; }
    var off: i64 = -1;
    if code[pos].a == plan.cursor {
        off = byte_address(code,pos,plan.cursor,0x2d);
        if off < 0 || pos >= code.len || code[pos].opcode != 0x20 { return false; }
        plan.sum = code[pos].a;
        pos += 1;
    } else {
        plan.sum = code[pos].a;
        pos += 1;
        off = byte_address(code,pos,plan.cursor,0x2d);
    }
    if plan.sum == plan.cursor || plan.sum == plan.limit { return false; }
    if off < 0 || pos+1 >= code.len || code[pos].opcode != 0x6a || !byte_op(code[pos+1],0x21,plan.sum) { return false; }
    plan.src = off as u32;
    pos += 2;
    return true;
}

// Prove that the two neighbor expressions reduce to i-1 and i+1
// inside the interval. Boundary values are evaluated by scalar Wasm.
fn byte_neighbor(code: const wdec::Instruction[:], pos: i64&, plan: ByteLoop, right: bool) -> i64 {
    let i = plan.cursor;
    if pos+15 >= code.len || !byte_op(code[pos],0x20,i) { return -1; }
    pos += 1;
    if right {
        if !byte_op(code[pos],0x41,1) || code[pos+1].opcode != 0x6a ||
           !byte_op(code[pos+2],0x20,plan.limit) || code[pos+3].opcode != 0x4f { return -1; }
        pos += 4;
    } else {
        if code[pos].opcode != 0x45 { return -1; }
        pos += 1;
    }
    if code[pos].opcode != 4 || (code[pos].u64_val as! i64) != -1 { return -1; }
    pos += 1;
    if code[pos].opcode == 0x41 { pos += 1; }
    else if byte_op(code[pos],0x20,plan.limit) && code[pos+1].opcode == 0x41 && code[pos+2].opcode == 0x6b {
        pos += 3;
    } else { return -1; }
    if code[pos].opcode != 5 || !byte_op(code[pos+1],0x20,i) || !byte_op(code[pos+2],0x41,1) ||
        code[pos+3].opcode != (if right { 0x6a } else { 0x6b }) || code[pos+4].opcode != 0xb || code[pos+5].opcode != 0x21 { return -1; }
    pos += 6;
    let dst = code[pos-1].a;
    return if dst == i || dst == plan.limit { -1 } else { dst as i64 };
}

fn byte_filter_plan(code: const wdec::Instruction[:], pos: i64&, plan: ByteLoop&) -> bool {
    let left = byte_neighbor(code,pos,plan,false);
    if left < 0 { return false; }
    let right = byte_neighbor(code,pos,plan,true);
    if right < 0 || left == right { return false; }
    let base = byte_address(code,pos,left as u32,0x2d);
    if base < 0 || byte_address(code,pos,plan.cursor,0x2d) != base || pos >= code.len || code[pos].opcode != 0x6a { return false; }
    pos += 1;
    if byte_address(code,pos,right as u32,0x2d) != base || pos+3 >= code.len ||
        code[pos].opcode != 0x6a || code[pos+1].opcode != 0x41 || code[pos+2].opcode != 0x6e ||
        code[pos+3].opcode != 0x21 { return false; }
    let d = code[pos+1].a as u64;
    let dst = code[pos+3].a;
    if dst == plan.cursor || dst == plan.limit || d < 2 { return false; }
    // ceil(2^16/d) gives exact quotients for sums 0..765 when
    // rounding error is strictly smaller than one remainder unit.
    let mul = (65535+d)/d;
    if (mul*d-65536)*765 >= 65536 { return false; }
    pos += 4;
    let out = byte_address(code,pos,plan.cursor,0);
    if out < 0 || pos+1 >= code.len || !byte_op(code[pos],0x20,dst) || code[pos+1].opcode != 0x3a ||
        code[pos+1].b != 0 || code[pos+1].u64_val > 0x7fffffff { return false; }
    let offset = out + (code[pos+1].u64_val as i64);
    if offset > 0x7fffffff || offset == base { return false; }
    plan.src = base as u32;
    plan.dst = offset as u32;
    plan.multiplier = mul as u32;
    pos += 2;
    return true;
}

fn byte_reduce(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], plan: ByteLoop, stride: i32) {
    let more = x64_new_label(a);
    // VEX zeroing also clears the upper half of the ZMM registers.
    a.code.append([0xc5,0xfd,0xef,0xc0]); // vpxor ymm0,ymm0,ymm0
    a.code.append([0xc5,0xf5,0xef,0xc9]); // vpxor ymm1,ymm1,ymm1
    x64_bind(a,more);
    // Sum groups of eight bytes. Dword addition wraps like i32.add.
    if a.isa >= 4 {
        a.code.append([0x62,0xd1,0x7d,0x48,0xf6,0x94,4]); // vpsadbw zmm2,zmm0,[r12+rax+src]
        binary::write_u32le(a.code,plan.src);
        a.code.append([0x62,0xf1,0x75,0x48,0xfe,0xca]); // vpaddd zmm1,zmm1,zmm2
    } else {
        a.code.append([0xc4,0xc1,0x7d,0xf6,0x94,4]); // vpsadbw ymm2,ymm0,[r12+rax+src]
        binary::write_u32le(a.code,plan.src);
        a.code.append([0xc5,0xf5,0xfe,0xca]); // vpaddd ymm1,ymm1,ymm2
    }
    x64_add_ri(a,false,RAX,stride);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_BE,more);
    if a.isa >= 4 {
        a.code.append([0x62,0xf3,0xfd,0x48,0x3b,0xca,1]); // vextracti64x4 ymm2,zmm1,1
        a.code.append([0xc5,0xf5,0xfe,0xca]); // vpaddd ymm1,ymm1,ymm2
    }
    a.code.append([0xc4,0xe3,0x7d,0x39,0xca,1]); // vextracti128 xmm2,ymm1,1
    a.code.append([0xc5,0xf1,0xfe,0xca]); // vpaddd xmm1,xmm1,xmm2
    a.code.append([0xc5,0xe9,0x73,0xd9,8]); // vpsrldq xmm2,xmm1,8
    a.code.append([0xc5,0xf1,0xfe,0xca]);
    a.code.append([0xc5,0xf9,0x7e,0xca]); // vmovd edx,xmm1
    sparse_load_local32(a,vs,offsets,RCX,plan.sum);
    x64_add_rr(a,false,RDX,RCX);
    sparse_store_local32(a,vs,offsets,plan.sum,RDX);
}

fn byte_filter(a: X64Asm&, plan: ByteLoop, lanes: i32) {
    x64_mov_ri32(a,RDX,plan.multiplier);
    if a.isa >= 4 {
        a.code.append([0x62,0xf2,0x7d,0x48,0x7b,0xda]); // vpbroadcastw zmm3,edx
    } else {
        a.code.append([0xc5,0xf9,0x6e,0xda]); // vmovd xmm3,edx
        a.code.append([0xc4,0xe2,0x7d,0x79,0xdb]); // vpbroadcastw ymm3,xmm3
    }
    let more = x64_new_label(a);
    x64_bind(a,more);
    for j in 3 {
        // vpmovzxbw widens one adjacent window into word lanes.
        if a.isa >= 4 { a.code.append([0x62,0xd2,0x7d,0x48,0x30]); }
        else { a.code.append([0xc4,0xc2,0x7d,0x30]); }
        a.code.append([0x84+8*(j as u8),4]);
        binary::write_u32le(a.code,((plan.src as i64)+j-1) as! u32);
    }
    if a.isa >= 4 {
        a.code.append([0x62,0xf1,0x7d,0x48,0xfd,0xc1]); // vpaddw zmm0,zmm0,zmm1
        a.code.append([0x62,0xf1,0x7d,0x48,0xfd,0xc2]); // vpaddw zmm0,zmm0,zmm2
        a.code.append([0x62,0xf1,0x7d,0x48,0xe4,0xc3]); // vpmulhuw zmm0,zmm0,zmm3
        a.code.append([0x62,0xd2,0x7e,0x48,0x30,0x84,4]); // vpmovwb [r12+rax+dst],zmm0
    } else {
        a.code.append([0xc5,0xfd,0xfd,0xc1]); // vpaddw ymm0,ymm0,ymm1
        a.code.append([0xc5,0xfd,0xfd,0xc2]); // vpaddw ymm0,ymm0,ymm2
        a.code.append([0xc5,0xfd,0xe4,0xc3]); // vpmulhuw ymm0,ymm0,ymm3
        // Only division by two can exceed 255. Wasm store8 truncates.
        if plan.multiplier == 32768 {
            a.code.append([0xc5,0xfd,0x71,0xf0,8]); // vpsllw ymm0,ymm0,8
            a.code.append([0xc5,0xfd,0x71,0xd0,8]); // vpsrlw ymm0,ymm0,8
        }
        a.code.append([0xc4,0xe3,0x7d,0x39,0xc1,1]); // vextracti128 xmm1,ymm0,1
        a.code.append([0xc5,0xf9,0x67,0xc1]); // vpackuswb xmm0,xmm0,xmm1
        a.code.append([0xc4,0xc1,0x7a,0x7f,0x84,4]); // vmovdqu [r12+rax+dst],xmm0
    }
    binary::write_u32le(a.code,plan.dst);
    // If less than a full vector remains, overlap the previous
    // vector. Only rewrite bytes we already produced. The range guard
    // proves that no output byte can affect any input byte.
    let done = x64_new_label(a);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_E,done);
    x64_add_ri(a,false,RAX,lanes);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_cmovcc(a,false,CC_A,RAX,RCX);
    x64_jmp(a,more);
    x64_bind(a,done);
    x64_add_ri(a,false,RAX,lanes);
}

fn x64_byte_loop(a: X64Asm&, vs: X64VState&, offsets: const i32[:], code: const wdec::Instruction[:]) {
    if code.len < 16 || (code[0].u64_val as! i64) != -64 || code[1].opcode != 0x20 ||
        code[2].opcode != 0x20 || code[3].opcode != 0x4f || !byte_op(code[4],0x0d,1) { return; }
    var plan = ByteLoop { cursor: code[1].a, limit: code[2].a, .. };
    if plan.cursor == plan.limit { return; }
    var pos: i64 = 5;
    if code[6].opcode == 0x45 {
        if !byte_filter_plan(code,pos,plan) { return; }
    } else if !byte_sum_plan(code,pos,plan) { return; }
    if pos+5 >= code.len || !byte_op(code[pos],0x20,plan.cursor) || !byte_op(code[pos+1],0x41,1) ||
       code[pos+2].opcode != 0x6a || !byte_op(code[pos+3],0x21,plan.cursor) ||
       !byte_op(code[pos+4],0x0c,0) || code[pos+5].opcode != 0xb { return; }
    let filter = plan.multiplier != 0;
    let lanes: i32 = if a.isa >= 4 { 32 } else { 16 };
    let stride: i32 = if filter { lanes+1 } else { lanes*2 };
    let base = if plan.dst > plan.src { plan.dst } else { plan.src };
    let bound = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff } else { vs.min_mem0_bytes };
    if bound <= base { return; }
    var cap = bound-(base as u64);
    if filter {
        let distance = if plan.dst > plan.src { plan.dst-plan.src } else { plan.src-plan.dst };
        if cap > distance { cap = distance; }
    }
    if cap < (stride as u64) { return; }
    let scalar = x64_new_label(a);
    sparse_load_local32(a,vs,offsets,RAX,plan.cursor);
    if filter {
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_E,scalar);
    }
    sparse_load_local32(a,vs,offsets,RCX,plan.limit);
    x64_cmp_ri(a,false,RCX,cap as i32);
    x64_jcc(a,CC_A,scalar);
    x64_sub_ri(a,false,RCX,stride);
    x64_jcc(a,CC_B,scalar);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_A,scalar);
    if filter { byte_filter(a,plan,lanes); }
    else { byte_reduce(a,vs,offsets,plan,stride); }
    a.code.append([0xc5,0xf8,0x77]); // vzeroupper
    sparse_store_local32(a,vs,offsets,plan.cursor,RAX);
    x64_bind(a,scalar);
    vs_bound_kill(vs,plan.cursor);
    if !filter { vs_bound_kill(vs,plan.sum); }
}
