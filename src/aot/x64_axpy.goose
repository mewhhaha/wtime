namespace waot;

import std;
import decode.module;
import aot.x64_asm;
import aot.x64_vreg;
import aot.x64_sparse;

fn axpy_address(code: const wdec::Instruction[:], base: u32, cursor: u32) -> bool {
    return code[0].opcode == 0x20 && code[0].a == base &&
        code[1].opcode == 0x20 && code[1].a == cursor &&
        code[2].opcode == 0x41 && code[2].a == 3 &&
        code[3].opcode == 0x74 && code[4].opcode == 0x6a;
}

fn axpy_memory(ins: const wdec::Instruction&, op: u16) -> bool {
    return ins.opcode == op && ins.b == 0 && ins.u64_val == 0;
}

// Consume whole vectors of dst[i] += scale * src[i] before the ordinary
// loop header. Only i changes. The scalar loop handles tails and traps.
fn x64_axpy_loop(a: X64Asm&, vs: X64VState&, offsets: const i32[:], code: const wdec::Instruction[:]) {
    if code.len < 32 || (code[0].u64_val as! i64) != -64 ||
        code[1].opcode != 0x20 || code[2].opcode != 0x20 || code[3].opcode != 0x4f ||
        code[4].opcode != 0x0d || code[4].a != 1 { return; }
    let cursor = code[1].a;
    let limit = code[2].a;
    let dst = code[5].a;
    let src = code[17].a;
    if cursor == limit || cursor == dst || cursor == src ||
        !axpy_address(code[5..],dst,cursor) || !axpy_address(code[10..],dst,cursor) ||
        !axpy_memory(code[15],0x2b) || code[16].opcode != 0x20 ||
        !axpy_address(code[17..],src,cursor) || !axpy_memory(code[22],0x2b) ||
        code[23].opcode != 0xa2 || code[24].opcode != 0xa0 || !axpy_memory(code[25],0x39) ||
        code[26].opcode != 0x20 || code[26].a != cursor || code[27].opcode != 0x41 ||
        code[27].a != 1 || code[28].opcode != 0x6a || code[29].opcode != 0x21 ||
        code[29].a != cursor || code[30].opcode != 0x0c || code[30].a != 0 ||
        code[31].opcode != 0x0b { return; }

    let lanes: i32 = if a.isa >= 4 { 8 } else if a.isa >= 3 { 4 } else { 2 };
    let scalar = x64_new_label(a);
    let more = x64_new_label(a);
    sparse_load_local32(a,vs,offsets,RAX,cursor);
    sparse_load_local32(a,vs,offsets,RCX,limit);
    sparse_load_local32(a,vs,offsets,RDI,dst);
    sparse_load_local32(a,vs,offsets,RDX,src);

    // Check both exclusive ends in 64 bits, before any memory access.
    // Capping at INT32_MAX also rules out wrap in the Wasm shift/add.
    x64_mov_rr(a,false,R11,RDI);
    x64_cmp_rr(a,false,RDI,RDX);
    x64_cmovcc(a,false,CC_B,R11,RDX);
    x64_lea_sib_scale_w(a,true,R11,R11,RCX,3);
    let cap = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff } else { vs.min_mem0_bytes };
    x64_cmp_ri(a,true,R11,cap as i32);
    x64_jcc(a,CC_A,scalar);

    // A forward store must not change a later load in the same vector.
    // The unsigned difference also admits destinations below the source.
    x64_mov_rr(a,false,R11,RDI);
    x64_sub_rr(a,false,R11,RDX);
    x64_cmp_ri(a,false,R11,lanes*8);
    x64_jcc(a,CC_B,scalar);
    x64_sub_ri(a,false,RCX,lanes);
    x64_jcc(a,CC_B,scalar);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_A,scalar);
    x64_add_rr(a,true,RDI,R12);
    x64_add_rr(a,true,RDX,R12);
    vs_emit_load_ret_scalar(a,vs,offsets,R11,vs_scalar_local_vval(vs,code[16].a));
    x64_movq_xmm_gpr(a,0,R11);
    if a.isa >= 4 { a.code.append([0x62,0xf2,0xfd,0x48,0x19,0xc0]); } // vbroadcastsd zmm0,xmm0
    else if a.isa >= 3 { a.code.append([0xc4,0xe2,0x7d,0x19,0xc0]); } // vbroadcastsd ymm0,xmm0
    else { x64_sse_op(a,0x66,0x14,0,0); } // unpcklpd xmm0,xmm0

    // Keep multiply and add separate to preserve both Wasm roundings.
    x64_bind(a,more);
    if a.isa >= 4 {
        a.code.append([0x62,0xf1,0xfd,0x48,0x59,0x0c,0xc2]); // vmulpd zmm1,zmm0,[rdx+rax*8]
        a.code.append([0x62,0xf1,0xf5,0x48,0x58,0x0c,0xc7]); // vaddpd zmm1,zmm1,[rdi+rax*8]
        a.code.append([0x62,0xf1,0xfd,0x48,0x11,0x0c,0xc7]); // vmovupd [rdi+rax*8],zmm1
    } else if a.isa >= 3 {
        a.code.append([0xc5,0xfd,0x59,0x0c,0xc2]);
        a.code.append([0xc5,0xf5,0x58,0x0c,0xc7]);
        a.code.append([0xc5,0xfd,0x11,0x0c,0xc7]);
    } else {
        a.code.append([0x66,0x0f,0x10,0x0c,0xc2]); // movupd xmm1,[rdx+rax*8]
        a.code.append([0x66,0x0f,0x10,0x14,0xc7]); // movupd xmm2,[rdi+rax*8]
        x64_sse_op(a,0x66,0x59,1,0);
        x64_sse_op(a,0x66,0x58,2,1);
        a.code.append([0x66,0x0f,0x11,0x14,0xc7]); // movupd [rdi+rax*8],xmm2
    }
    x64_add_ri(a,false,RAX,lanes);
    x64_cmp_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_BE,more);
    if a.isa >= 3 { a.code.append([0xc5,0xf8,0x77]); }
    sparse_store_local32(a,vs,offsets,cursor,RAX);
    x64_bind(a,scalar);
    vs_bound_kill(vs,cursor);
}
