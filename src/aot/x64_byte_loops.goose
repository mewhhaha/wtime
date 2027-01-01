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
    needle: i32 = -1,
    // Parallel multiplicative-XOR byte hash fields (prime != 0)
    prime: u32 = 0,
    sub_const: u32 = 0,
    has_store: bool = false,
}

fn byte_addr_comm(code: const wdec::Instruction[:], pos: i64&, cursor: u32, op: u16) -> i64 {
    if pos >= code.len { return -1; }
    var off: i64 = 0;
    if byte_op(code[pos], 0x20, cursor) {
        pos += 1;
        if pos+2 < code.len && code[pos].opcode == 0x41 && code[pos+1].opcode == 0x6a {
            off = code[pos].a as i64;
            pos += 2;
        }
    } else if pos+2 < code.len && code[pos].opcode == 0x41 && byte_op(code[pos+1], 0x20, cursor) && code[pos+2].opcode == 0x6a {
        off = code[pos].a as i64;
        pos += 3;
    } else {
        return -1;
    }
    if op != 0 {
        if pos >= code.len || code[pos].opcode != op || code[pos].b != 0 || code[pos].u64_val > 0x7fffffff { return -1; }
        off += code[pos].u64_val as i64;
        pos += 1;
    }
    return if off >= 0 && off <= 0x7fffffff { off } else { -1 };
}

// Recognize counted byte-hash loop:
//   v = load8_u(src + i) [ - sub_c ];
//   [ store8(dst + i, v); ]
//   h = (h ^ v) * P_odd;
fn byte_hash_plan(code: const wdec::Instruction[:], pos: i64&, plan: ByteLoop&) -> bool {
    let start = pos;
    let src = byte_addr_comm(code, pos, plan.cursor, 0x2d);
    if src < 0 || pos >= code.len || code[pos].opcode != 0x21 { pos = start; return false; }
    let vloc = code[pos].a;
    if vloc == plan.cursor || vloc == plan.limit { pos = start; return false; }
    pos += 1;
    var sub_c: u32 = 0;
    if pos + 3 < code.len && byte_op(code[pos], 0x20, vloc) && code[pos+1].opcode == 0x41
        && code[pos+2].opcode == 0x6b && byte_op(code[pos+3], 0x21, vloc) {
        // A wrapping byte subtraction must never pass the 0..15 test.
        if code[pos+1].a > 240 { pos = start; return false; }
        sub_c = code[pos+1].a;
        pos += 4;
    }
    var has_store = false;
    var dst: u32 = 0;
    let store_save = pos;
    let d_off = byte_addr_comm(code, pos, plan.cursor, 0);
    if d_off >= 0 && pos + 1 < code.len && byte_op(code[pos], 0x20, vloc)
        && code[pos+1].opcode == 0x3a && code[pos+1].b == 0 && code[pos+1].u64_val <= 0x7fffffff {
        let total_d = d_off + (code[pos+1].u64_val as i64);
        if total_d <= 0x7fffffff && total_d != src {
            has_store = true;
            dst = total_d as u32;
            pos += 2;
        } else { pos = store_save; }
    } else { pos = store_save; }
    // Match h = (h ^ v) * P or (v ^ h) * P with odd P.
    if pos + 5 >= code.len { pos = start; return false; }
    var hloc: u32 = 0;
    if code[pos].opcode == 0x20 && byte_op(code[pos+1], 0x20, vloc) {
        hloc = code[pos].a;
    } else if byte_op(code[pos], 0x20, vloc) && code[pos+1].opcode == 0x20 {
        hloc = code[pos+1].a;
    } else { pos = start; return false; }
    if hloc == plan.cursor || hloc == plan.limit || hloc == vloc { pos = start; return false; }
    if code[pos+2].opcode != 0x73 || code[pos+3].opcode != 0x41 || code[pos+4].opcode != 0x6c
        || !byte_op(code[pos+5], 0x21, hloc) { pos = start; return false; }
    let prime = code[pos+3].a;
    if (prime & 1) == 0 { pos = start; return false; }
    pos += 6;
    plan.src = src as u32;
    plan.dst = dst;
    plan.has_store = has_store;
    plan.sub_const = sub_c;
    plan.sum = hloc;
    plan.prime = prime;
    return true;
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

fn byte_sum_plan(code: const wdec::Instruction[:], pos: i64&, plan: ByteLoop&, allow_count: bool = false) -> bool {
    if code[pos].opcode != 0x20 { return false; }
    let load_first = code[pos].a == plan.cursor;
    if !load_first {
        plan.sum = code[pos].a;
        pos += 1;
    }
    let off = byte_address(code,pos,plan.cursor,0x2d);
    if off < 0 { return false; }
    // A fused filter and sum must accumulate every byte, never a comparison.
    if allow_count && pos+1 < code.len && code[pos].opcode == 0x41 &&
       code[pos].a <= 255 && code[pos+1].opcode == 0x46 {
        plan.needle = code[pos].a as i32;
        pos += 2;
    }
    if load_first {
        if pos >= code.len || code[pos].opcode != 0x20 { return false; }
        plan.sum = code[pos].a;
        pos += 1;
    }
    if plan.sum == plan.cursor || plan.sum == plan.limit { return false; }
    if pos+1 >= code.len || code[pos].opcode != 0x6a || !byte_op(code[pos+1],0x21,plan.sum) { return false; }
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
    if plan.needle >= 0 {
        x64_mov_ri32(a,RDX,plan.needle as u32);
        a.code.append([0xc5,0xf9,0x6e,0xda]); // vmovd xmm3,edx
        a.code.append([0xc4,0xe2,0x7d,0x78,0xdb]); // vpbroadcastb ymm3,xmm3
    }
    x64_bind(a,more);
    // Sum groups of eight bytes. Dword addition wraps like i32.add.
    if plan.needle >= 0 {
        // Turn each 0xff equality mask into 1 before summing the bytes.
        a.code.append([0xc4,0xc1,0x65,0x74,0x94,4]); // vpcmpeqb ymm2,ymm3,[r12+rax+src]
        binary::write_u32le(a.code,plan.src);
        a.code.append([0xc5,0xfd,0xf8,0xd2]); // vpsubb ymm2,ymm0,ymm2
        a.code.append([0xc5,0xed,0xf6,0xd0]); // vpsadbw ymm2,ymm2,ymm0
        a.code.append([0xc5,0xf5,0xfe,0xca]); // vpaddd ymm1,ymm1,ymm2
    } else if stride == 64 {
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
    if stride == 64 {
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

fn bh_pow32(base: u32, exp: u32) -> u32 {
    var r: u32 = 1;
    var a: u32 = base;
    var e: u32 = exp;
    while e != 0 {
        if (e & 1) != 0 { r = r * a; }
        a = a * a;
        e = e >> 1;
    }
    return r;
}

// 3-byte VEX.256.66.0F.WIG op dst, src1, src2 (registers 0..15)
fn bh_vex256_66_0f(a: X64Asm&, op: u8, dst: u8, src1: u8, src2: u8) {
    let b1: u8 = ((if dst < 8 { 1 } else { 0 }) << 7) | 0x40 | ((if src2 < 8 { 1 } else { 0 }) << 5) | 1;
    let b2: u8 = (((15 - src1) & 15) << 3) | 5;
    let modrm: u8 = 0xc0 | ((dst & 7) << 3) | (src2 & 7);
    a.code.append([0xc4, b1, b2, op, modrm]);
}

fn bh_vpxor(a: X64Asm&, dst: u8, src1: u8, src2: u8) { bh_vex256_66_0f(a, 0xef, dst, src1, src2); }
fn bh_vpand(a: X64Asm&, dst: u8, src1: u8, src2: u8) { bh_vex256_66_0f(a, 0xdb, dst, src1, src2); }
fn bh_vmovdqa(a: X64Asm&, dst: u8, src: u8) { bh_vex256_66_0f(a, 0x6f, dst, 0, src); }

// Pure-AVX2 inclusive 256-bit prefix-XOR in ymm4 (uses ymm5 scratch, ymm15 zero).
fn bh_prefix_xor_256(a: X64Asm&) {
    let shifts: u8[6] = [1, 2, 4, 8, 16, 32];
    for sh in shifts {
        a.code.append([0xc5, 0xd5, 0x73, 0xf4, sh]); // vpsllq ymm5, ymm4, sh
        a.code.append([0xc5, 0xdd, 0xef, 0xe5]);     // vpxor ymm4, ymm4, ymm5
    }
    // Bit 63 -> 64..127 and bit 191 -> 192..255
    a.code.append([0xc5, 0xfd, 0x70, 0xec, 0x55]);   // vpshufd ymm5, ymm4, 0x55
    a.code.append([0xc5, 0xd5, 0x72, 0xe5, 0x1f]);   // vpsrad ymm5, ymm5, 31
    a.code.append([0xc5, 0xd5, 0x73, 0xfd, 0x08]);   // vpslldq ymm5, ymm5, 8
    a.code.append([0xc5, 0xdd, 0xef, 0xe5]);         // vpxor ymm4, ymm4, ymm5
    // Bit 127 -> 128..255
    a.code.append([0xc5, 0xf9, 0x70, 0xec, 0xff]);   // vpshufd xmm5, xmm4, 0xff
    a.code.append([0xc5, 0xd1, 0x72, 0xe5, 0x1f]);   // vpsrad xmm5, xmm5, 31
    a.code.append([0xc4, 0xe3, 0x05, 0x38, 0xed, 0x01]); // vinserti128 ymm5, ymm15, xmm5, 1
    a.code.append([0xc5, 0xdd, 0xef, 0xe5]);         // vpxor ymm4, ymm4, ymm5
}

// Broadcast bit 255 of ymm4 across all 256 bits of ymm5.
fn bh_top_bit_256(a: X64Asm&) {
    a.code.append([0xc4, 0xe3, 0x7d, 0x39, 0xe5, 0x01]); // vextracti128 xmm5, ymm4, 1
    a.code.append([0xc5, 0xf9, 0x70, 0xed, 0xff]);       // vpshufd xmm5, xmm5, 0xff
    a.code.append([0xc5, 0xd1, 0x72, 0xe5, 0x1f]);       // vpsrad xmm5, xmm5, 31
    a.code.append([0xc4, 0xe3, 0x55, 0x46, 0xed, 0x00]); // vperm2i128 ymm5, ymm5, ymm5, 0
}

// Add bit-plane `src_reg` into S[start_pos..3] (ymm12..ymm14), tracking validity at compile time.
fn bh_add_plane(a: X64Asm&, src_reg: u8, start_pos: i64, s_valid: bool[4]&) {
    var carry_reg = src_reg;
    var pos = start_pos;
    while pos < 4 {
        let sreg: u8 = (11 + pos) as u8;
        if !s_valid[pos] {
            bh_vmovdqa(a, sreg, carry_reg);
            s_valid[pos] = true;
            return;
        }
        if pos == 3 {
            bh_vpxor(a, sreg, sreg, carry_reg);
            return;
        }
        bh_vpand(a, 7, sreg, carry_reg);
        bh_vpxor(a, sreg, sreg, carry_reg);
        carry_reg = 7;
        pos += 1;
    }
}

// Pure-AVX2 3-phase 256-byte bit-sliced parallel multiplicative-XOR byte hash.
// Runs in tiles of up to 16 super-chunks (4096 bytes, 2048-byte stack buffer).
// Handles any odd 32-bit prime P, optional byte subtraction, and optional store.
// Falls back cleanly to the ordinary scalar loop on any byte >= 16 (or < sub_c) or tail < 256.
fn byte_hash_256(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], plan: ByteLoop, stack_checked: bool) {
    let scalar = x64_new_label(a);
    let p = plan.prime;
    let p32 = bh_pow32(p, 32);
    let p256 = bh_pow32(p, 256);

    // Emit 192 bytes of aligned rodata: W32[0..31] (128B) + byte_idx (32B) + bit_mask (32B).
    while (a.rodata.len & 31) != 0 { a.rodata.push(0); }
    let ro_off = a.rodata.len;
    var w32: u32[32] = [0; 32];
    w32[31] = p;
    var wk: i64 = 30;
    while wk >= 0 { w32[wk] = w32[wk + 1] * p; wk -= 1; }
    for k in 32 { binary::write_u32le(a.rodata, w32[k]); }
    for b in 4 { for _ in 8 { a.rodata.push(b as u8); } }
    for _ in 4 { a.rodata.append([0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80]); }

    // Bounds & length check before saving registers or touching stack.
    let base = if plan.has_store && plan.dst > plan.src { plan.dst } else { plan.src };
    let bound = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff } else { vs.min_mem0_bytes };
    if bound <= base { return; }
    var cap = bound - (base as u64);
    if plan.has_store {
        let dist = if plan.dst > plan.src { plan.dst - plan.src } else { plan.src - plan.dst };
        if cap > dist { cap = dist; }
    }
    // Leave the final iteration to Wasm to materialize the value local
    // on every control-flow path, including backedges to an outer loop.
    if cap < 257 { return; }

    sparse_load_local32(a, vs, offsets, RAX, plan.cursor);
    sparse_load_local32(a, vs, offsets, RCX, plan.limit);
    x64_cmp_ri(a, false, RCX, cap as i32);
    x64_jcc(a, CC_A, scalar);
    x64_mov_rr(a, false, RDX, RCX);
    x64_sub_rr(a, false, RDX, RAX);
    x64_jcc(a, CC_B, scalar);
    x64_cmp_ri(a, false, RDX, 257);
    x64_jcc(a, CC_B, scalar);
    x64_sub_ri(a, false, RCX, 1);
    if stack_checked {
        x64_lea_disp(a, RDX, RSP, -(2368 + 4160));
        x64_alu_rm(a, true, 0x3b, RDX, R15, 88); // cmp rdx, [r15+88]
        x64_jcc(a, CC_B, scalar);
    }

    // Save callee-saved/pinned regs we use as tile registers (6 pushes = 48B, keeps 16B align).
    // RAX = cursor (i), RCX = limit_eff (limit-1), RBX = h_pow, R8 = nq, R9 = max_q, R10 = ro_ptr
    sparse_load_local32(a, vs, offsets, R11, plan.sum);
    x64_push(a, RBX); x64_push(a, RSI); x64_push(a, R8);
    x64_push(a, R9); x64_push(a, R10); x64_push(a, R14);
    x64_sub_ri(a, true, RSP, 2304);
    // Stack layout:
    //   [rsp + 0 .. 2047]:    tile buf (16 super-chunks x 128B: D0/X0 @+0, D1/X1 @+32, D2/X2 @+64, D3/X3 @+96)
    //   [rsp + 2048 .. 2175]: acc0..acc3 save (128B)
    //   [rsp + 2176 .. 2303]: xi0..xi3 save (128B)
    x64_mov_rr(a, false, RBX, R11); // RBX = h_pow
    x64_lea_rip(a, R10, 2, ro_off); // R10 = rodata base
    // Zero acc0..acc3 in [rsp + 2048 .. 2175]
    a.code.append([0xc5, 0xfd, 0xef, 0xc0]); // vpxor ymm0, ymm0, ymm0
    for k in 4 {
        a.code.append([0xc5, 0xfe, 0x7f, 0x84, 0x24]); // vmovdqu [rsp + 2048 + k*32], ymm0
        binary::write_u32le(a.code, (2048 + k * 32) as u32);
    }
    // Initialize xi0..xi3 in [rsp + 2176 .. 2303] from bits 0..3 of RBX (h0)
    for b in 4 {
        x64_mov_rr(a, false, RDX, RBX);
        if b > 0 { x64_shift_imm(a, false, 5, RDX, b as u8); }
        x64_alu_ri(a, false, 4, RDX, 1); // and edx, 1
        a.code.append([0xf7, 0xda]);     // neg edx -> 0 or -1
        a.code.append([0xc5, 0xf9, 0x6e, 0xc2]);       // vmovd xmm0, edx
        a.code.append([0xc4, 0xe2, 0x7d, 0x58, 0xc0]); // vpbroadcastd ymm0, xmm0
        a.code.append([0xc5, 0xfe, 0x7f, 0x84, 0x24]); // vmovdqu [rsp + 2176 + b*32], ymm0
        binary::write_u32le(a.code, (2176 + b * 32) as u32);
    }

    let tile_loop = x64_new_label(a);
    let tile_done = x64_new_label(a);
    let p1_q_loop = x64_new_label(a);
    let p1_s_loop = x64_new_label(a);
    let p1_end = x64_new_label(a);
    let p2_loop = x64_new_label(a);
    let p3_q_loop = x64_new_label(a);
    let p3_s_loop = x64_new_label(a);

    x64_bind(a, tile_loop);
    // max_q = min((limit_eff - i) >> 8, 16)
    x64_mov_rr(a, false, R9, RCX);
    x64_sub_rr(a, false, R9, RAX);
    x64_shift_imm(a, false, 5, R9, 8);
    x64_test_rr(a, false, R9, R9);
    x64_jcc(a, CC_E, tile_done);
    x64_mov_ri32(a, RDX, 16);
    x64_cmp_rr(a, false, R9, RDX);
    x64_cmovcc(a, false, CC_A, R9, RDX);

    // ===== PHASE 1: check, sub, store, extract D0..D3 into [rsp + q*128] =====
    if plan.sub_const != 0 {
        x64_mov_ri32(a, RDX, plan.sub_const);
        a.code.append([0xc5, 0xf9, 0x6e, 0xfa]);       // vmovd xmm7, edx
        a.code.append([0xc4, 0xe2, 0x7d, 0x78, 0xff]); // vpbroadcastb ymm7, xmm7
    }
    x64_mov_ri32(a, RDX, 0xf0);
    a.code.append([0xc5, 0x79, 0x6e, 0xc2]);           // vmovd xmm8, edx
    a.code.append([0xc4, 0x42, 0x7d, 0x78, 0xc0]);     // vpbroadcastb ymm8, xmm8

    x64_xor_rr(a, false, R8, R8);   // R8 = nq = 0
    x64_mov_rr(a, true, RSI, RSP);  // RSI = qbuf = rsp + nq*128
    x64_mov_rr(a, false, RDI, RAX); // RDI = byte index
    x64_bind(a, p1_q_loop);
    x64_cmp_rr(a, false, R8, R9);
    x64_jcc(a, CC_AE, p1_end);
    x64_xor_rr(a, false, R14, R14); // R14 = s*4 = 0..28
    x64_bind(a, p1_s_loop);
    a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x84, 0x3c]); // vmovdqu ymm0, [r12+rdi+src]
    binary::write_u32le(a.code, plan.src);
    if plan.sub_const != 0 {
        a.code.append([0xc5, 0xc5, 0xd8, 0xd0]);       // vpsubusb ymm2, ymm7, ymm0
        a.code.append([0xc4, 0xe2, 0x7d, 0x17, 0xd2]); // vptest ymm2, ymm2
        x64_jcc(a, CC_NE, p1_end);
        a.code.append([0xc5, 0xfd, 0xf8, 0xc7]);       // vpsubb ymm0, ymm0, ymm7
    }
    a.code.append([0xc4, 0xc2, 0x7d, 0x17, 0xc0]);     // vptest ymm0, ymm8 (0xf0)
    x64_jcc(a, CC_NE, p1_end);
    if plan.has_store {
        a.code.append([0xc4, 0xc1, 0x7e, 0x7f, 0x84, 0x3c]); // vmovdqu [r12+rdi+dst], ymm0
        binary::write_u32le(a.code, plan.dst);
    }
    a.code.append([0xc5, 0xfd, 0x71, 0xf0, 0x04]);     // vpsllw ymm0, ymm0, 4
    // Extract D3, D2, D1, D0 into [rsi + r14 + 96/64/32/0]
    let offs_d: i32[4] = [96, 64, 32, 0];
    for bi in 4 {
        a.code.append([0xc5, 0xfd, 0xd7, 0xd0]);       // vpmovmskb edx, ymm0
        x64_store_idx32_d(a, RSI, R14, RDX, offs_d[bi]);
        if bi < 3 { a.code.append([0xc5, 0xfd, 0xfc, 0xc0]); } // vpaddb ymm0, ymm0, ymm0
    }
    x64_add_ri(a, false, RDI, 32);
    x64_add_ri(a, false, R14, 4);
    x64_cmp_ri(a, false, R14, 32);
    x64_jcc(a, CC_B, p1_s_loop);
    x64_add_ri(a, true, RSI, 128);
    x64_add_ri(a, false, R8, 1);
    x64_jmp(a, p1_q_loop);
    x64_bind(a, p1_end);
    x64_test_rr(a, false, R8, R8);
    x64_jcc(a, CC_E, tile_done);

    // ===== PHASE 2: pure-AVX2 256-bit bit-sliced prefix-XOR =====
    // Load xi0..xi3 into ymm8..ymm11, zero into ymm15
    for b in 4 {
        let b1: u8 = ((if (8+b) < 8 { 1 } else { 0 }) << 7) | 0x40 | 0x20 | 1;
        let modrm: u8 = 0x84 | (((8 + b) & 7) << 3) as u8;
        a.code.append([0xc4, b1, 0x7e, 0x6f, modrm, 0x24]); // vmovdqu ymm{8+b}, [rsp + 2176 + b*32]
        binary::write_u32le(a.code, (2176 + b * 32) as u32);
    }
    bh_vpxor(a, 15, 15, 15);
    x64_mov_rr(a, true, RSI, RSP);
    x64_mov_rr(a, false, R14, R8); // loop counter = nq
    let p4: u32 = p & 15;
    x64_bind(a, p2_loop);
    a.code.append([0xc5, 0xfe, 0x6f, 0x06]);       // vmovdqu ymm0, [rsi+0]
    a.code.append([0xc5, 0xfe, 0x6f, 0x4e, 0x20]); // vmovdqu ymm1, [rsi+32]
    a.code.append([0xc5, 0xfe, 0x6f, 0x56, 0x40]); // vmovdqu ymm2, [rsi+64]
    a.code.append([0xc5, 0xfe, 0x6f, 0x5e, 0x60]); // vmovdqu ymm3, [rsi+96]
    var s_valid: bool[4] = [false, false, false, false];
    for b in 4 {
        let dreg: u8 = b as u8;
        let xireg: u8 = (8 + b) as u8;
        let sreg: u8 = (11 + b) as u8;
        if b > 0 && s_valid[b] { bh_vpxor(a, 4, dreg, sreg); }
        else { bh_vmovdqa(a, 4, dreg); }
        bh_prefix_xor_256(a);
        // X_b = p_b ^ M_b ^ xi_b = (p_b ^ D_b [^ S_b]) ^ xi_b
        bh_vpxor(a, 5, 4, dreg);
        if b > 0 && s_valid[b] { bh_vpxor(a, 5, 5, sreg); }
        bh_vpxor(a, 5, 5, xireg);
        // Store X_b back to [rsi + b*32]
        if b == 0 { a.code.append([0xc5, 0xfe, 0x7f, 0x2e]); }
        else { a.code.append([0xc5, 0xfe, 0x7f, 0x6e, (b * 32) as u8]); }
        // Y_b = X_b ^ D_b (needed before b==3)
        if b < 3 { bh_vpxor(a, 6, 5, dreg); }
        // Update xi_b ^= top_bit_256(p_b)
        bh_top_bit_256(a);
        bh_vpxor(a, xireg, xireg, 5);
        // Add Y_b into S[b+s..3] for each set bit s of p4 = P & 15
        if b < 3 {
            if b > 0 && s_valid[b] {
                // s == 0 carry from adding Y_b to S[b]
                bh_vpand(a, 7, 6, sreg);
                bh_add_plane(a, 7, b + 1, s_valid);
            }
            for s in 1..(4 - b) {
                if ((p4 >> (s as u32)) & 1) != 0 {
                    bh_add_plane(a, 6, b + s, s_valid);
                }
            }
        }
    }
    x64_imul_rri(a, false, RBX, RBX, p256 as! i32);
    x64_add_ri(a, true, RSI, 128);
    x64_sub_ri(a, false, R14, 1);
    x64_jcc(a, CC_NE, p2_loop);
    // Save updated xi0..xi3 back to [rsp + 2176 .. 2303]
    for b in 4 {
        let b1: u8 = ((if (8+b) < 8 { 1 } else { 0 }) << 7) | 0x40 | 0x20 | 1;
        let modrm: u8 = 0x84 | (((8 + b) & 7) << 3) as u8;
        a.code.append([0xc4, b1, 0x7e, 0x7f, modrm, 0x24]); // vmovdqu [rsp + 2176 + b*32], ymm{8+b}
        binary::write_u32le(a.code, (2176 + b * 32) as u32);
    }

    // ===== PHASE 3: expand X0..X3 -> delta and Horner-accumulate into acc0..acc3 =====
    // Load acc0..acc3 into ymm12..ymm15, byte_idx -> ymm8, bit_mask -> ymm9, vP32 -> ymm10, zero -> ymm11
    for k in 4 {
        let reg = (12 + k) as u8;
        let modrm: u8 = 0x84 | ((reg & 7) << 3);
        a.code.append([0xc4, 0x61, 0x7e, 0x6f, modrm, 0x24]); // vmovdqu ymm{12+k}, [rsp + 2048 + k*32]
        binary::write_u32le(a.code, (2048 + k * 32) as u32);
    }
    // Load byte_idx -> ymm8, bit_mask -> ymm9 from [r10 + 128/160]
    a.code.append([0xc4, 0x41, 0x7e, 0x6f, 0x82]); binary::write_u32le(a.code, 128); // vmovdqu ymm8, [r10+128]
    a.code.append([0xc4, 0x41, 0x7e, 0x6f, 0x8a]); binary::write_u32le(a.code, 160); // vmovdqu ymm9, [r10+160]
    x64_mov_ri32(a, RDX, p32);
    a.code.append([0xc5, 0x79, 0x6e, 0xd2]);       // vmovd xmm10, edx
    a.code.append([0xc4, 0x42, 0x7d, 0x58, 0xd2]); // vpbroadcastd ymm10, xmm10
    bh_vpxor(a, 11, 11, 11); // ymm11 = 0
    if !plan.has_store && plan.sub_const != 0 {
        x64_mov_ri32(a, RDX, plan.sub_const);
        a.code.append([0xc5, 0xf9, 0x6e, 0xfa]);       // vmovd xmm7, edx
        a.code.append([0xc4, 0xe2, 0x7d, 0x78, 0xff]); // vpbroadcastb ymm7, xmm7
    }
    x64_mov_rr(a, true, RSI, RSP);  // RSI = qbuf + s*4
    x64_mov_rr(a, false, RDI, RAX); // RDI = byte index
    x64_mov_rr(a, false, R14, R8);  // R14 = nq remaining
    x64_bind(a, p3_q_loop);
    x64_mov_ri32(a, RDX, 8);
    x64_bind(a, p3_s_loop);
    // Bit 3: x = 0 - mask3
    a.code.append([0xc4, 0xe2, 0x7d, 0x58, 0x46, 0x60]); // vpbroadcastd ymm0, [rsi+96]
    a.code.append([0xc4, 0xc2, 0x7d, 0x00, 0xc0]);       // vpshufb ymm0, ymm0, ymm8
    a.code.append([0xc4, 0xc1, 0x7d, 0xdb, 0xc1]);       // vpand ymm0, ymm0, ymm9
    a.code.append([0xc4, 0xc1, 0x7d, 0x74, 0xc1]);       // vpcmpeqb ymm0, ymm0, ymm9
    a.code.append([0xc5, 0xa5, 0xf8, 0xc8]);             // vpsubb ymm1, ymm11, ymm0
    // Bits 2, 1, 0: x = 2*x - mask
    let b_offs: u8[3] = [0x40, 0x20, 0x00];
    for bo in b_offs {
        if bo == 0 { a.code.append([0xc4, 0xe2, 0x7d, 0x58, 0x06]); }
        else { a.code.append([0xc4, 0xe2, 0x7d, 0x58, 0x46, bo]); }
        a.code.append([0xc4, 0xc2, 0x7d, 0x00, 0xc0]);
        a.code.append([0xc4, 0xc1, 0x7d, 0xdb, 0xc1]);
        a.code.append([0xc4, 0xc1, 0x7d, 0x74, 0xc1]);
        a.code.append([0xc5, 0xf5, 0xfc, 0xc9]); // vpaddb ymm1, ymm1, ymm1
        a.code.append([0xc5, 0xf5, 0xf8, 0xc8]); // vpsubb ymm1, ymm1, ymm0
    }
    // Load d into ymm2 (from dst if already stored, else from src and subtract)
    a.code.append([0xc4, 0xc1, 0x7e, 0x6f, 0x94, 0x3c]); // vmovdqu ymm2, [r12+rdi+off]
    binary::write_u32le(a.code, if plan.has_store { plan.dst } else { plan.src });
    if !plan.has_store && plan.sub_const != 0 {
        a.code.append([0xc5, 0xed, 0xf8, 0xd7]); // vpsubb ymm2, ymm2, ymm7
    }
    a.code.append([0xc5, 0xf5, 0xef, 0xc2]); // vpxor ymm0, ymm1, ymm2  (y = x ^ d)
    a.code.append([0xc5, 0xfd, 0xf8, 0xc9]); // vpsubb ymm1, ymm0, ymm1 (delta = y - x)
    // Horner accumulate 4 x 8 signed i8 -> i32 into ymm12..ymm15
    a.code.append([0xc4, 0xe2, 0x7d, 0x21, 0xc1]); // vpmovsxbd ymm0, xmm1
    a.code.append([0xc4, 0x42, 0x1d, 0x40, 0xe2]); // vpmulld ymm12, ymm12, ymm10
    a.code.append([0xc5, 0x1d, 0xfe, 0xe0]);       // vpaddd ymm12, ymm12, ymm0
    a.code.append([0xc5, 0xe9, 0x73, 0xd9, 0x08]); // vpsrldq xmm2, xmm1, 8
    a.code.append([0xc4, 0xe2, 0x7d, 0x21, 0xc2]); // vpmovsxbd ymm0, xmm2
    a.code.append([0xc4, 0x42, 0x15, 0x40, 0xea]); // vpmulld ymm13, ymm13, ymm10
    a.code.append([0xc5, 0x15, 0xfe, 0xe8]);       // vpaddd ymm13, ymm13, ymm0
    a.code.append([0xc4, 0xe3, 0x7d, 0x39, 0xc9, 0x01]); // vextracti128 xmm1, ymm1, 1
    a.code.append([0xc4, 0xe2, 0x7d, 0x21, 0xc1]); // vpmovsxbd ymm0, xmm1
    a.code.append([0xc4, 0x42, 0x0d, 0x40, 0xf2]); // vpmulld ymm14, ymm14, ymm10
    a.code.append([0xc5, 0x0d, 0xfe, 0xf0]);       // vpaddd ymm14, ymm14, ymm0
    a.code.append([0xc5, 0xe9, 0x73, 0xd9, 0x08]); // vpsrldq xmm2, xmm1, 8
    a.code.append([0xc4, 0xe2, 0x7d, 0x21, 0xc2]); // vpmovsxbd ymm0, xmm2
    a.code.append([0xc4, 0x42, 0x05, 0x40, 0xfa]); // vpmulld ymm15, ymm15, ymm10
    a.code.append([0xc5, 0x05, 0xfe, 0xf8]);       // vpaddd ymm15, ymm15, ymm0

    x64_add_ri(a, true, RSI, 4);
    x64_add_ri(a, false, RDI, 32);
    x64_sub_ri(a, false, RDX, 1);
    x64_jcc(a, CC_NE, p3_s_loop);
    x64_add_ri(a, true, RSI, 96); // 8*4 + 96 = 128 bytes to next super-chunk!
    x64_sub_ri(a, false, R14, 1);
    x64_jcc(a, CC_NE, p3_q_loop);

    // Save acc0..acc3 back to [rsp + 2048 .. 2175]
    for k in 4 {
        let reg = (12 + k) as u8;
        let modrm: u8 = 0x84 | ((reg & 7) << 3);
        a.code.append([0xc4, 0x61, 0x7e, 0x7f, modrm, 0x24]);
        binary::write_u32le(a.code, (2048 + k * 32) as u32);
    }
    // Advance cursor i += nq << 8
    x64_mov_rr(a, false, RDX, R8);
    x64_shift_imm(a, false, 4, RDX, 8);
    x64_add_rr(a, false, RAX, RDX);
    x64_cmp_rr(a, false, R8, R9);
    x64_jcc(a, CC_E, tile_loop);

    x64_bind(a, tile_done);
    // Finalize: load acc0..acc3, multiply by W32[0..31] at [r10], horizontal sum, add to RBX (h_pow)!
    for k in 4 {
        let reg = (12 + k) as u8;
        let modrm: u8 = 0x84 | ((reg & 7) << 3);
        a.code.append([0xc4, 0x61, 0x7e, 0x6f, modrm, 0x24]);
        binary::write_u32le(a.code, (2048 + k * 32) as u32);
    }
    x64_mov_rr(a, true, RDX, R10);
    a.code.append([0xc4, 0x62, 0x1d, 0x40, 0x22]);       // vpmulld ymm12, ymm12, [rdx]
    a.code.append([0xc4, 0x62, 0x15, 0x40, 0x6a, 0x20]); // vpmulld ymm13, ymm13, [rdx+32]
    a.code.append([0xc4, 0x62, 0x0d, 0x40, 0x72, 0x40]); // vpmulld ymm14, ymm14, [rdx+64]
    a.code.append([0xc4, 0x62, 0x05, 0x40, 0x7a, 0x60]); // vpmulld ymm15, ymm15, [rdx+96]
    a.code.append([0xc4, 0x41, 0x1d, 0xfe, 0xe5]);       // vpaddd ymm12, ymm12, ymm13
    a.code.append([0xc4, 0x41, 0x0d, 0xfe, 0xf7]);       // vpaddd ymm14, ymm14, ymm15
    a.code.append([0xc4, 0x41, 0x1d, 0xfe, 0xe6]);       // vpaddd ymm12, ymm12, ymm14
    a.code.append([0xc4, 0x63, 0x7d, 0x39, 0xe0, 0x01]); // vextracti128 xmm0, ymm12, 1
    a.code.append([0xc4, 0xc1, 0x79, 0xfe, 0xc4]);       // vpaddd xmm0, xmm0, xmm12
    a.code.append([0xc5, 0xf1, 0x73, 0xd8, 0x08]);       // vpsrldq xmm1, xmm0, 8
    a.code.append([0xc5, 0xf9, 0xfe, 0xc1]);             // vpaddd xmm0, xmm0, xmm1
    a.code.append([0xc5, 0xf1, 0x73, 0xd8, 0x04]);       // vpsrldq xmm1, xmm0, 4
    a.code.append([0xc5, 0xf9, 0xfe, 0xc1]);             // vpaddd xmm0, xmm0, xmm1
    a.code.append([0xc5, 0xf9, 0x7e, 0xc2]);             // vmovd edx, xmm0
    a.code.append([0xc5, 0xf8, 0x77]);                   // vzeroupper
    x64_add_rr(a, false, RDX, RBX);
    x64_add_ri(a, true, RSP, 2304);
    x64_pop(a, R14); x64_pop(a, R10); x64_pop(a, R9);
    x64_pop(a, R8); x64_pop(a, RSI); x64_pop(a, RBX);
    sparse_store_local32(a, vs, offsets, plan.cursor, RAX);
    sparse_store_local32(a, vs, offsets, plan.sum, RDX);
    x64_bind(a, scalar);
}

// Clang unrolls sums and equality counts four ways. Validated Wasm with
// only these operands and i32.add can group the additions in any order.
fn byte_unrolled(code: const wdec::Instruction[:], plan: ByteLoop&) -> bool {
    var i: i64 = 1;
    var sums: i64 = 0;
    var adds: i64 = 0;
    var loads: i64 = 0;
    var offsets: i64[4] = [0;4];
    var lo: i64 = 0x7fffffff;
    while i < code.len {
        if byte_op(code[i],0x20,plan.sum) { sums += 1; i += 1; continue; }
        if code[i].opcode == 0x6a { adds += 1; i += 1; continue; }
        let off = byte_address(code,i,plan.cursor,0x2d);
        if off < 0 || loads >= 4 { return false; }
        offsets[loads] = off;
        lo = min(lo,off);
        var needle: i32 = -1;
        if i+1 < code.len && code[i].opcode == 0x41 && code[i].a <= 255 && code[i+1].opcode == 0x46 {
            needle = code[i].a as i32;
            i += 2;
        }
        if loads > 0 && needle != plan.needle { return false; }
        plan.needle = needle;
        loads += 1;
    }
    if sums != 1 || adds != 4 || loads != 4 { return false; }
    var mask: u32 = 0;
    for off in offsets {
        if off-lo > 3 { return false; }
        mask |= (1 as u32) << ((off-lo) as u32);
    }
    plan.src = lo as u32;
    return mask == 15;
}

// Return the increment for a recognized post-tested scan. At most one
// accumulator and four loads with up to seven instructions each precede set.
fn byte_post_step(code: const wdec::Instruction[:], plan: ByteLoop&) -> i32 {
    var pos: i64 = 1;
    while pos <= 30 && pos+8 < code.len && code[pos].opcode != 0x21 { pos += 1; }
    if pos+8 >= code.len || code[pos].opcode != 0x21 || code[pos+1].opcode != 0x20 ||
       !byte_op(code[pos+7],0x0d,0) || code[pos+8].opcode != 0xb { return 0; }

    if code[pos+2].opcode == 0x20 {
        // limit != (i += 4)
        plan.sum = code[pos].a;
        plan.limit = code[pos+1].a;
        plan.cursor = code[pos+2].a;
        if plan.sum == plan.cursor || plan.sum == plan.limit || plan.cursor == plan.limit ||
           !byte_op(code[pos+3],0x41,4) || code[pos+4].opcode != 0x6a ||
           !byte_op(code[pos+5],0x22,plan.cursor) || code[pos+6].opcode != 0x47 ||
           !byte_unrolled(code[..pos],plan) { return 0; }
        return 4;
    }

    // (i += 1) < limit
    plan.cursor = code[pos+1].a;
    plan.limit = code[pos+5].a;
    var body: i64 = 1;
    if plan.cursor == plan.limit || !byte_op(code[pos+2],0x41,1) || code[pos+3].opcode != 0x6a ||
       !byte_op(code[pos+4],0x22,plan.cursor) || code[pos+5].opcode != 0x20 ||
       code[pos+6].opcode != 0x49 || !byte_sum_plan(code,body,plan,true) || body != pos+1 { return 0; }
    return 1;
}

fn x64_byte_loop(a: X64Asm&, vs: X64VState&, offsets: const i32[:], code: const wdec::Instruction[:], stack_checked: bool = false, probe: bool = false) -> bool {
    if code.len < 15 || (code[0].u64_val as! i64) != -64 || code[1].opcode != 0x20 { return false; }
    var plan = ByteLoop { cursor: code[1].a, limit: code[2].a, .. };
    var post_step: i32 = 0;
    if code[2].opcode != 0x20 || code[3].opcode != 0x4f || !byte_op(code[4],0x0d,1) {
        post_step = byte_post_step(code,plan);
        if post_step == 0 { return false; }
    } else {
        if plan.cursor == plan.limit { return false; }
        var pos: i64 = 5;
        if code[6].opcode == 0x45 {
            if !byte_filter_plan(code,pos,plan) { return false; }
        } else if !byte_sum_plan(code,pos,plan,true) {
            pos = 5;
            if a.isa < 3 || !byte_hash_plan(code,pos,plan) { return false; }
        }
        if pos+5 >= code.len || !byte_op(code[pos],0x20,plan.cursor) || !byte_op(code[pos+1],0x41,1) ||
           code[pos+2].opcode != 0x6a || !byte_op(code[pos+3],0x21,plan.cursor) ||
           !byte_op(code[pos+4],0x0c,0) || code[pos+5].opcode != 0xb { return false; }
    }
    if probe { return true; }
    if plan.prime != 0 {
        if stack_checked && (vs.pinned_mask & vs_reg_bit(R15)) != 0 { return false; }
        byte_hash_256(a, vs, offsets, plan, stack_checked);
        vs_bound_kill(vs, plan.cursor);
        vs_bound_kill(vs, plan.sum);
        return false;
    }
    let filter = plan.multiplier != 0;
    let lanes: i32 = if a.isa >= 4 { 32 } else { 16 };
    let stride: i32 = if plan.needle >= 0 { 32 } else if filter { lanes+1 } else { lanes*2 };
    let base = if plan.dst > plan.src { plan.dst } else { plan.src };
    let bound = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff } else { vs.min_mem0_bytes };
    if bound <= base { return false; }
    var cap = bound-(base as u64);
    if filter {
        let distance = if plan.dst > plan.src { plan.dst-plan.src } else { plan.src-plan.dst };
        if cap > distance { cap = distance; }
    }
    if cap < (stride as u64) { return false; }
    let scalar = x64_new_label(a);
    sparse_load_local32(a,vs,offsets,RAX,plan.cursor);
    if filter {
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_E,scalar);
    }
    sparse_load_local32(a,vs,offsets,RCX,plan.limit);
    x64_cmp_ri(a,false,RCX,cap as i32);
    x64_jcc(a,CC_A,scalar);
    if post_step == 4 {
        // A != loop can only finish if the limit is reachable by this step.
        x64_mov_rr(a,false,RDX,RCX);
        x64_sub_rr(a,false,RDX,RAX);
        x64_test_ri(a,false,RDX,3);
        x64_jcc(a,CC_NE,scalar);
    }
    // Leave one iteration for the original post-test, even on exact multiples.
    x64_sub_ri(a,false,RCX,stride+post_step);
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
    return true;
}

fn byte_filter_avx2_step(a: X64Asm&, src: u32, dst: u32, accum_sad: bool) {
    for j in 3 {
        a.code.append([0xc4,0xc2,0x7d,0x30,0x84+8*(j as u8),0x04]); // vpmovzxbw ymm{j},[r12+rax+src+j-1]
        binary::write_u32le(a.code,((src as i64)+j-1) as! u32);
    }
    a.code.append([0xc5,0xfd,0xfd,0xc1]); // vpaddw ymm0,ymm0,ymm1
    a.code.append([0xc5,0xfd,0xfd,0xc2]); // vpaddw ymm0,ymm0,ymm2
    a.code.append([0xc5,0xfd,0xe4,0xc3]); // vpmulhuw ymm0,ymm0,ymm3
    for j in 3 {
        a.code.append([0xc4,0xc2,0x7d,0x30,0xa4+8*(j as u8),0x04]); // vpmovzxbw ymm{4+j},[r12+rax+src+15+j]
        binary::write_u32le(a.code,((src as i64)+15+j) as! u32);
    }
    a.code.append([0xc5,0xdd,0xfd,0xe5]); // vpaddw ymm4,ymm4,ymm5
    a.code.append([0xc5,0xdd,0xfd,0xe6]); // vpaddw ymm4,ymm4,ymm6
    a.code.append([0xc5,0xdd,0xe4,0xe3]); // vpmulhuw ymm4,ymm4,ymm3
    a.code.append([0xc5,0xfd,0x67,0xc4]); // vpackuswb ymm0,ymm0,ymm4
    if accum_sad {
        a.code.append([0xc5,0xc5,0xf6,0xd0]);       // vpsadbw ymm2, ymm7, ymm0 (qword-order invariant)
        a.code.append([0xc4,0x61,0x3d,0xfe,0xc2]);  // vpaddd ymm8, ymm8, ymm2
    }
    a.code.append([0xc4,0xe3,0xfd,0x00,0xc0,0xd8]); // vpermq ymm0,ymm0,0xd8
    a.code.append([0xc4,0xc1,0x7e,0x7f,0x84,0x04]); // vmovdqu [r12+rax+dst],ymm0
    binary::write_u32le(a.code,dst);
}

// Recognize a clamped 3-tap byte_filter block immediately followed by a byte_reduce
// block summing the same dst buffer over [0..limit). Fuses both into a single AVX2
// pass (zero reload from dst) with exact masked tail and edge reconstruction.
fn byte_filter_reduce_region(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, ip: i64, end_ip: i64,
                             offsets: const i32[:], done_ip: i64&, done_lbl: i64&) {
    if a.isa < 3 { return; }
    let c = m.insns[ip..end_ip];
    if c.len < 48 { return; }
    if c[0].opcode != 0x02 || (c[0].u64_val as! i64) != -64 ||
       c[1].opcode != 0x03 || (c[1].u64_val as! i64) != -64 ||
       c[2].opcode != 0x20 || c[3].opcode != 0x20 || c[4].opcode != 0x4f ||
       !byte_op(c[5], 0x0d, 1) { return; }
    var fplan = ByteLoop { cursor: c[2].a, limit: c[3].a, .. };
    if fplan.cursor == fplan.limit { return; }
    var pos: i64 = 6;
    // Verify clamped boundary expressions explicitly: left(0)=0, right(limit-1)=limit-1.
    let left_start = pos;
    let left_loc = byte_neighbor(c, pos, fplan, false);
    if left_loc < 0 || c[left_start + 3].opcode != 0x41 || c[left_start + 3].a != 0 { return; }
    let right_start = pos;
    let right_loc = byte_neighbor(c, pos, fplan, true);
    if right_loc < 0 || right_loc == left_loc ||
       !byte_op(c[right_start + 6], 0x20, fplan.limit) ||
       !byte_op(c[right_start + 7], 0x41, 1) || c[right_start + 8].opcode != 0x6b { return; }
    pos = left_start;
    // Packing saturates to a byte. A divisor of two can produce 382,
    // which Wasm truncates, so keep the original two loops in that case.
    if !byte_filter_plan(c, pos, fplan) || fplan.multiplier > 21846 { return; }
    let dst_loc = c[pos - 2].a;
    if pos + 7 >= c.len || !byte_op(c[pos], 0x20, fplan.cursor) || !byte_op(c[pos+1], 0x41, 1) ||
       c[pos+2].opcode != 0x6a || !byte_op(c[pos+3], 0x21, fplan.cursor) ||
       !byte_op(c[pos+4], 0x0c, 0) || c[pos+5].opcode != 0x0b || c[pos+6].opcode != 0x0b { return; }
    pos += 7;

    // Match optional resets between filter block and reduce block: cursor2 = 0 and optional sum = 0.
    var sum_reset = false;
    var sum_reset_loc: u32 = 0;
    var cur2_reset = false;
    var cur2_loc: u32 = 0;
    for _ in 2 {
        if pos + 2 < c.len && c[pos].opcode == 0x41 && c[pos].a == 0 && c[pos+1].opcode == 0x21 {
            let l = c[pos+1].a;
            if l == fplan.limit { return; }
            if !cur2_reset { cur2_reset = true; cur2_loc = l; }
            else if !sum_reset && l != cur2_loc { sum_reset = true; sum_reset_loc = l; }
            else { return; }
            pos += 2;
        }
    }
    if !cur2_reset { return; }

    // Match immediately following byte_reduce block over [0..limit) reading fplan.dst.
    if pos + 16 > c.len || c[pos].opcode != 0x02 || (c[pos].u64_val as! i64) != -64 ||
       c[pos+1].opcode != 0x03 || (c[pos+1].u64_val as! i64) != -64 ||
       c[pos+2].opcode != 0x20 || c[pos+3].opcode != 0x20 || c[pos+4].opcode != 0x4f ||
       !byte_op(c[pos+5], 0x0d, 1) { return; }
    var splan = ByteLoop { cursor: c[pos+2].a, limit: c[pos+3].a, .. };
    if splan.limit != fplan.limit { return; }
    // Handle either ordering of the two `0; local.set` resets (cur2/sum).
    var sum_is_reset = false;
    if splan.cursor == cur2_loc {
        if sum_reset { sum_is_reset = true; }
    } else if sum_reset && splan.cursor == sum_reset_loc {
        sum_is_reset = true;
        sum_reset_loc = cur2_loc;
    } else { return; }
    pos += 6;
    if !byte_sum_plan(c, pos, splan) || splan.src != fplan.dst { return; }
    if sum_is_reset && splan.sum != sum_reset_loc { return; }
    if splan.sum == fplan.cursor || splan.sum == fplan.limit ||
       (splan.sum as i64) == left_loc || (splan.sum as i64) == right_loc ||
       splan.sum == dst_loc { return; }
    if pos + 7 > c.len || !byte_op(c[pos], 0x20, splan.cursor) || !byte_op(c[pos+1], 0x41, 1) ||
       c[pos+2].opcode != 0x6a || !byte_op(c[pos+3], 0x21, splan.cursor) ||
       !byte_op(c[pos+4], 0x0c, 0) || c[pos+5].opcode != 0x0b || c[pos+6].opcode != 0x0b { return; }
    pos += 7;

    let base = if fplan.dst > fplan.src { fplan.dst } else { fplan.src };
    let bound = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff } else { vs.min_mem0_bytes };
    if bound <= (base as u64) { return; }
    var cap = bound - (base as u64);
    let dist = if fplan.dst > fplan.src { fplan.dst - fplan.src } else { fplan.src - fplan.dst };
    if cap > (dist as u64) { cap = dist as u64; }
    if cap < 34 { return; }

    // 64-byte tail mask table in rodata: 32 bytes of 0x00 followed by 32 bytes of 0xFF.
    var mask_bytes: u8[64] = [0; 64];
    for k in 32..64 { mask_bytes[k] = 0xFF; }
    let mask_ro = x64_add_rodata(a, mask_bytes);

    vs_flush(a, vs, offsets, true);
    vs_gpcache_clear(vs);
    vs_vcache_clear(vs);

    let fallback = x64_new_label(a);
    let done = x64_new_label(a);
    let more = x64_new_label(a);
    let tail_done = x64_new_label(a);

    sparse_load_local32(a, vs, offsets, RAX, fplan.cursor);
    x64_test_rr(a, false, RAX, RAX);
    x64_jcc(a, CC_NE, fallback);
    sparse_load_local32(a, vs, offsets, RCX, fplan.limit);
    x64_cmp_ri(a, false, RCX, 34);
    x64_jcc(a, CC_B, fallback);
    x64_cmp_ri(a, false, RCX, cap as i32);
    x64_jcc(a, CC_A, fallback);

    // Broadcast multiplier (u16) into ymm3, zero ymm7 (sad zero) and ymm8 (sum accum).
    x64_mov_ri32(a, RDX, fplan.multiplier);
    a.code.append([0xc5,0xf9,0x6e,0xda]);       // vmovd xmm3, edx
    a.code.append([0xc4,0xe2,0x7d,0x79,0xdb]);  // vpbroadcastw ymm3, xmm3
    a.code.append([0xc5,0xc5,0xef,0xff]);       // vpxor ymm7, ymm7, ymm7
    a.code.append([0xc4,0x41,0x3d,0xef,0xc0]);  // vpxor ymm8, ymm8, ymm8

    // Interior AVX2 loop: RAX = 1 .. RCX = limit - 33 (step 32).
    x64_sub_ri(a, false, RCX, 33);
    x64_mov_ri32(a, RAX, 1);
    x64_align16(a);
    x64_bind(a, more);
    byte_filter_avx2_step(a, fplan.src, fplan.dst, true);
    x64_add_ri(a, false, RAX, 32);
    x64_cmp_rr(a, false, RAX, RCX);
    x64_jcc(a, CC_BE, more);

    // If RAX < limit - 1 (= RCX + 32), run one masked overlapping vector at RCX.
    x64_lea_disp_w(a, false, RDX, RCX, 32);
    x64_cmp_rr(a, false, RAX, RDX);
    x64_jcc(a, CC_AE, tail_done);
    x64_sub_rr(a, false, RDX, RAX);             // RDX = rem in 1..31
    x64_mov_rr(a, false, RAX, RCX);
    byte_filter_avx2_step(a, fplan.src, fplan.dst, false);
    x64_mov_rodata_addr(a, RDI, mask_ro);
    a.code.append([0xc5,0xfe,0x6f,0x14,0x17]);  // vmovdqu ymm2, [rdi + rdx]
    a.code.append([0xc5,0xfd,0xdb,0xc2]);       // vpand ymm0, ymm0, ymm2
    a.code.append([0xc5,0xc5,0xf6,0xd0]);       // vpsadbw ymm2, ymm7, ymm0
    a.code.append([0xc4,0x61,0x3d,0xfe,0xc2]);  // vpaddd ymm8, ymm8, ymm2
    x64_bind(a, tail_done);

    // Horizontal sum of ymm8 -> EDX, then vzeroupper.
    a.code.append([0xc4,0x63,0x7d,0x39,0xc2,0x01]); // vextracti128 xmm2, ymm8, 1
    a.code.append([0xc4,0xc1,0x69,0xfe,0xd0]);      // vpaddd xmm2, xmm2, xmm8
    a.code.append([0xc5,0xf1,0x73,0xda,0x08]);      // vpsrldq xmm1, xmm2, 8
    a.code.append([0xc5,0xe9,0xfe,0xd1]);           // vpaddd xmm2, xmm2, xmm1
    a.code.append([0xc5,0xf9,0x7e,0xd2]);           // vmovd edx, xmm2
    a.code.append([0xc5,0xf8,0x77]);                // vzeroupper

    // Scalar edge i = 0: dst[0] = ((2*src[0] + src[1]) * multiplier) >> 16.
    x64_load_disp8_zx(a, RAX, R12, fplan.src as! i32);
    x64_load_disp8_zx(a, R11, R12, (fplan.src + 1) as! i32);
    x64_lea_sib_scale_w(a, false, RAX, R11, RAX, 1);
    x64_imul_rri(a, false, RAX, RAX, fplan.multiplier as! i32);
    x64_shift_imm(a, false, 5, RAX, 16);
    x64_store_disp8(a, R12, fplan.dst as! i32, RAX);
    x64_add_rr(a, false, RDX, RAX);

    // Scalar edge i = limit - 1: dst[limit-1] = ((src[limit-2] + 2*src[limit-1]) * mul) >> 16.
    x64_add_ri(a, false, RCX, 33); // RCX = limit
    x64_lea_disp_w(a, false, RDI, RCX, -1); // limit - 1
    x64_load_idx8_zx_d(a, RAX, R12, RDI, (fplan.src as! i32) - 1);
    x64_load_idx8_zx_d(a, R11, R12, RDI, fplan.src as! i32);
    x64_lea_sib_scale_w(a, false, R11, RAX, R11, 1);
    x64_imul_rri(a, false, R11, R11, fplan.multiplier as! i32);
    x64_shift_imm(a, false, 5, R11, 16);
    x64_store_idx8_d(a, R12, RDI, R11, fplan.dst as! i32);
    x64_add_rr(a, false, RDX, R11);

    // Reconstruct exact post-loop local state in Wasm execution order
    // (left -> right -> pixel -> cursor -> sum) so shared registers match Wasm semantics.
    if !sum_is_reset {
        sparse_load_local32(a, vs, offsets, RAX, splan.sum);
        x64_add_rr(a, false, RDX, RAX);
    }
    x64_lea_disp_w(a, false, RAX, RDI, -1);
    sparse_store_local32(a, vs, offsets, left_loc as u32, RAX);
    sparse_store_local32(a, vs, offsets, right_loc as u32, RDI);
    sparse_store_local32(a, vs, offsets, dst_loc, R11);
    sparse_store_local32(a, vs, offsets, fplan.cursor, RCX);
    if splan.cursor != fplan.cursor { sparse_store_local32(a, vs, offsets, splan.cursor, RCX); }
    sparse_store_local32(a, vs, offsets, splan.sum, RDX);
    x64_jmp(a, done);

    x64_bind(a, fallback);
    done_ip = ip + pos;
    done_lbl = done;
}
