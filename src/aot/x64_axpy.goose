namespace waot;

import std;
import decode.module;
import aot.x64_asm;
import aot.x64_library;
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
fn x64_axpy_loop(a: X64Asm&, vs: X64VState&, offsets: const i32[:], code: const wdec::Instruction[:], probe: bool = false) -> bool {
    if code.len < 32 || (code[0].u64_val as! i64) != -64 ||
        code[1].opcode != 0x20 || code[2].opcode != 0x20 || code[3].opcode != 0x4f ||
        code[4].opcode != 0x0d || code[4].a != 1 { return false; }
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
        code[31].opcode != 0x0b { return false; }
    if probe { return true; }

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
    return true;
}

fn gemm_vex3(a: X64Asm&, r: u8, x: u8, b: u8, m: u8, w: u8, vvvv: u8, l: u8, pp: u8, op: u8) {
    let b1: u8 = ((if r != 0 { 0 } else { 1 }) << 7) | ((if x != 0 { 0 } else { 1 }) << 6) |
                 ((if b != 0 { 0 } else { 1 }) << 5) | (m & 31);
    let b2: u8 = ((w & 1) << 7) | (((~vvvv) & 15) << 3) | ((l & 1) << 2) | (pp & 3);
    a.code.push(0xc4);
    a.code.push(b1);
    a.code.push(b2);
    a.code.push(op);
}

fn gemm_vmem_pd(a: X64Asm&, op: u8, ymm: u8, base: u8, disp: i32) {
    gemm_vex3(a, ymm >> 3, 0, base >> 3, 1, 0, 0, 1, 1, op);
    let low = base & 7;
    if disp == 0 && low != 5 {
        a.code.push(((ymm & 7) << 3) | low);
        if low == 4 { a.code.push(0x24); }
    } else if disp >= -128 && disp <= 127 {
        a.code.push(0x40 | ((ymm & 7) << 3) | low);
        if low == 4 { a.code.push(0x24); }
        a.code.push((disp & 0xff) as u8);
    } else {
        a.code.push(0x80 | ((ymm & 7) << 3) | low);
        if low == 4 { a.code.push(0x24); }
        a.code.push((disp & 0xff) as u8);
        a.code.push(((disp >> 8) & 0xff) as u8);
        a.code.push(((disp >> 16) & 0xff) as u8);
        a.code.push(((disp >> 24) & 0xff) as u8);
    }
}

fn gemm_vmovupd_ld(a: X64Asm&, yd: u8, base: u8, disp: i32) { gemm_vmem_pd(a, 0x10, yd, base, disp); }
fn gemm_vmovupd_st(a: X64Asm&, base: u8, ys: u8, disp: i32) { gemm_vmem_pd(a, 0x11, ys, base, disp); }
fn gemm_vmovapd_ld(a: X64Asm&, yd: u8, base: u8, disp: i32) { gemm_vmem_pd(a, 0x28, yd, base, disp); }
fn gemm_vmovapd_st(a: X64Asm&, base: u8, ys: u8, disp: i32) { gemm_vmem_pd(a, 0x29, ys, base, disp); }

fn gemm_vbcast_sib8(a: X64Asm&, yd: u8, base: u8, idx: u8) {
    gemm_vex3(a, yd >> 3, idx >> 3, base >> 3, 2, 0, 0, 1, 1, 0x19);
    let low = base & 7;
    if low == 5 {
        a.code.push(0x44 | ((yd & 7) << 3));
        a.code.push(0xc0 | ((idx & 7) << 3) | low);
        a.code.push(0);
    } else {
        a.code.push(0x04 | ((yd & 7) << 3));
        a.code.push(0xc0 | ((idx & 7) << 3) | low);
    }
}

fn gemm_vbcast_sib8_d(a: X64Asm&, yd: u8, base: u8, idx: u8, disp: i8) {
    gemm_vex3(a, yd >> 3, idx >> 3, base >> 3, 2, 0, 0, 1, 1, 0x19);
    let low = base & 7;
    a.code.push(0x44 | ((yd & 7) << 3));
    a.code.push(0xc0 | ((idx & 7) << 3) | low);
    a.code.push(disp as! u8);
}

fn gemm_vpd_rrr(a: X64Asm&, op: u8, yd: u8, yv: u8, ym: u8) {
    gemm_vex3(a, yd >> 3, 0, ym >> 3, 1, 0, yv, 1, 1, op);
    a.code.push(0xc0 | ((yd & 7) << 3) | (ym & 7));
}

// Match row offset calculation: ((idx * n) << 3) [+ base] -> dst_loc.
fn gemm_match_row(code: const wdec::Instruction[:], pos: i64&, idx: u32, n: u32,
                  base_out: u64&, dst_out: u32&) -> bool {
    let p = pos;
    if p + 6 > code.len { return false; }
    // Form 1: i32.const base; local.get idx; local.get n; i32.mul; i32.const 3; i32.shl; i32.add; local.set dst
    if p + 8 <= code.len && code[p].opcode == 0x41 &&
       code[p+1].opcode == 0x20 && code[p+1].a == idx &&
       code[p+2].opcode == 0x20 && code[p+2].a == n &&
       code[p+3].opcode == 0x6c && code[p+4].opcode == 0x41 && code[p+4].a == 3 &&
       code[p+5].opcode == 0x74 && code[p+6].opcode == 0x6a && code[p+7].opcode == 0x21 {
        base_out = code[p].a as u64;
        dst_out = code[p+7].a;
        pos = p + 8;
        return true;
    }
    // Form 2: local.get idx; local.get n; i32.mul; i32.const 3; i32.shl; [i32.const base; i32.add;] local.set dst
    if code[p].opcode == 0x20 && code[p].a == idx &&
       code[p+1].opcode == 0x20 && code[p+1].a == n &&
       code[p+2].opcode == 0x6c && code[p+3].opcode == 0x41 && code[p+3].a == 3 &&
       code[p+4].opcode == 0x74 {
        if code[p+5].opcode == 0x21 {
            base_out = 0;
            dst_out = code[p+5].a;
            pos = p + 6;
            return true;
        }
        if p + 8 <= code.len && code[p+5].opcode == 0x41 && code[p+6].opcode == 0x6a && code[p+7].opcode == 0x21 {
            base_out = code[p+5].a as u64;
            dst_out = code[p+7].a;
            pos = p + 8;
            return true;
        }
    }
    return false;
}

fn gemm_store_local64(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], idx: u32, src: u8) {
    let lr = vs.local_reg[idx];
    if lr >= 0 {
        let r = lr as! u8;
        if r != src { x64_mov_rr(a, true, r, src); }
    } else {
        x64_mov_mr(a, true, RBP, vs_ldisp(vs, offsets, idx), src);
    }
}

fn gemm_load_local64(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], dst: u8, idx: u32) {
    let lr = vs.local_reg[idx];
    if lr >= 0 {
        let r = lr as! u8;
        if r != dst { x64_mov_rr(a, true, dst, r); }
    } else {
        x64_mov_rm(a, true, dst, RBP, vs_ldisp(vs, offsets, idx));
    }
}

// Recognize an outer i-k-j row-major square f64 GEMM loop nest
// (C[i,j] += A[i,k] * B[k,j]) and execute it via a packed-B 4x8 AVX2
// micro-kernel preserving exact ascending-k separate mul/add rounding.
fn x64_gemm_loop(a: X64Asm&, vs: X64VState&, offsets: const i32[:],
                 code: const wdec::Instruction[:], has_stack_floor: bool, probe: bool = false) -> bool {
    if code.len < 76 || code[0].opcode != 0x03 || (code[0].u64_val as! i64) != -64 ||
       code[1].opcode != 0x20 || code[2].opcode != 0x20 || code[3].opcode != 0x4f ||
       code[4].opcode != 0x0d || code[4].a != 1 { return false; }
    let i_loc = code[1].a;
    let n_loc = code[2].a;
    if i_loc == n_loc { return false; }

    var p: i64 = 5;
    var a_base: u64 = 0;
    var a_row: u32 = 0;
    if !gemm_match_row(code, p, i_loc, n_loc, a_base, a_row) { return false; }

    var c_base: u64 = 0;
    var c_row: u32 = 0;
    if p + 4 <= code.len && a_base == 0 && code[p].opcode == 0x41 &&
       code[p+1].opcode == 0x20 && code[p+1].a == a_row &&
       code[p+2].opcode == 0x6a && code[p+3].opcode == 0x21 {
        c_base = code[p].a as u64;
        c_row = code[p+3].a;
        p += 4;
    } else if p + 4 <= code.len && a_base == 0 && code[p].opcode == 0x20 && code[p].a == a_row &&
              code[p+1].opcode == 0x41 && code[p+2].opcode == 0x6a && code[p+3].opcode == 0x21 {
        c_base = code[p+1].a as u64;
        c_row = code[p+3].a;
        p += 4;
    } else if !gemm_match_row(code, p, i_loc, n_loc, c_base, c_row) {
        return false;
    }

    // k = 0; block; loop; if k >= n br 1;
    if p + 9 > code.len || code[p].opcode != 0x41 || code[p].a != 0 || code[p+1].opcode != 0x21 { return false; }
    let k_loc = code[p+1].a;
    p += 2;
    if code[p].opcode != 0x02 || (code[p].u64_val as! i64) != -64 ||
       code[p+1].opcode != 0x03 || (code[p+1].u64_val as! i64) != -64 ||
       code[p+2].opcode != 0x20 || code[p+2].a != k_loc ||
       code[p+3].opcode != 0x20 || code[p+3].a != n_loc ||
       code[p+4].opcode != 0x4f || code[p+5].opcode != 0x0d || code[p+5].a != 1 { return false; }
    p += 6;

    // a_ik = f64.load(a_row + (k << 3))
    if p + 7 > code.len || !axpy_address(code[p..], a_row, k_loc) ||
       !axpy_memory(code[p+5], 0x2b) || code[p+6].opcode != 0x21 { return false; }
    let aik_loc = code[p+6].a;
    p += 7;

    // b_row = b_base + ((k * n) << 3)
    var b_base: u64 = 0;
    var b_row: u32 = 0;
    if !gemm_match_row(code, p, k_loc, n_loc, b_base, b_row) { return false; }

    // j = 0; block; loop(axpy)
    if p + 35 > code.len || code[p].opcode != 0x41 || code[p].a != 0 || code[p+1].opcode != 0x21 { return false; }
    let j_loc = code[p+1].a;
    p += 2;
    if code[p].opcode != 0x02 || (code[p].u64_val as! i64) != -64 { return false; }
    p += 1;
    let inner = code[p..];
    if inner.len < 32 || inner[0].opcode != 0x03 || (inner[0].u64_val as! i64) != -64 ||
       inner[1].opcode != 0x20 || inner[1].a != j_loc ||
       inner[2].opcode != 0x20 || inner[2].a != n_loc ||
       inner[3].opcode != 0x4f || inner[4].opcode != 0x0d || inner[4].a != 1 ||
       !axpy_address(inner[5..], c_row, j_loc) || !axpy_address(inner[10..], c_row, j_loc) ||
       !axpy_memory(inner[15], 0x2b) || inner[16].opcode != 0x20 || inner[16].a != aik_loc ||
       !axpy_address(inner[17..], b_row, j_loc) || !axpy_memory(inner[22], 0x2b) ||
       inner[23].opcode != 0xa2 || inner[24].opcode != 0xa0 || !axpy_memory(inner[25], 0x39) ||
       inner[26].opcode != 0x20 || inner[26].a != j_loc || inner[27].opcode != 0x41 || inner[27].a != 1 ||
       inner[28].opcode != 0x6a || inner[29].opcode != 0x21 || inner[29].a != j_loc ||
       inner[30].opcode != 0x0c || inner[30].a != 0 || inner[31].opcode != 0x0b { return false; }
    p += 32;
    // end inner block; k += 1; br 0; end k loop; end k block; i += 1; br 0; end i loop
    if p + 14 > code.len || code[p].opcode != 0x0b ||
       code[p+1].opcode != 0x20 || code[p+1].a != k_loc || code[p+2].opcode != 0x41 || code[p+2].a != 1 ||
       code[p+3].opcode != 0x6a || code[p+4].opcode != 0x21 || code[p+4].a != k_loc ||
       code[p+5].opcode != 0x0c || code[p+5].a != 0 || code[p+6].opcode != 0x0b || code[p+7].opcode != 0x0b ||
       code[p+8].opcode != 0x20 || code[p+8].a != i_loc || code[p+9].opcode != 0x41 || code[p+9].a != 1 ||
       code[p+10].opcode != 0x6a || code[p+11].opcode != 0x21 || code[p+11].a != i_loc ||
       code[p+12].opcode != 0x0c || code[p+12].a != 0 || code[p+13].opcode != 0x0b { return false; }

    let lids: u32[8] = [n_loc, i_loc, k_loc, j_loc, a_row, b_row, c_row, aik_loc];
    for ii in 8 {
        if offsets.len > 0 && !vs_is_scalar_local(offsets, lids[ii]) { return false; }
        for jj in ii { if lids[ii] == lids[jj] { return false; } }
    }
    if a_base > 0x7fffffff || b_base > 0x7fffffff || c_base > 0x7fffffff { return false; }
    let max_base = if a_base >= b_base && a_base >= c_base { a_base }
                   else if b_base >= c_base { b_base } else { c_base };
    if offsets.len > 0 && vs.min_mem0_bytes <= max_base { return false; }
    if probe { return true; }
    let cap = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff as u64 } else { vs.min_mem0_bytes };

    vs_flush(a, vs, offsets, true);
    vs_gpcache_clear(vs);
    vs_vcache_clear(vs);

    let fallback = x64_new_label(a);
    sparse_load_local32(a, vs, offsets, RAX, i_loc);
    x64_test_rr(a, false, RAX, RAX);
    x64_jcc(a, CC_NE, fallback);
    sparse_load_local32(a, vs, offsets, RCX, n_loc);
    x64_cmp_ri(a, false, RCX, 8);
    x64_jcc(a, CC_B, fallback);
    x64_cmp_ri(a, false, RCX, 256);
    x64_jcc(a, CC_A, fallback);

    // bytes = n * n * 8 in RDX
    x64_mov_rr(a, true, RDX, RCX);
    x64_imul_rr(a, true, RDX, RCX);
    x64_shift_imm(a, true, 4, RDX, 3);

    // Check max_base + bytes <= cap (covers a, b, c bounds and rules out 32-bit wrap).
    x64_mov_ri_opt(a, true, R11, max_base);
    x64_add_rr(a, true, R11, RDX);
    x64_cmp_ri(a, true, R11, cap as i32);
    x64_jcc(a, CC_A, fallback);

    // Non-aliasing of C with A and B: |c_base - a_base| >= bytes && |c_base - b_base| >= bytes.
    let diff_ca = if c_base >= a_base { c_base - a_base } else { a_base - c_base };
    let diff_cb = if c_base >= b_base { c_base - b_base } else { b_base - c_base };
    let min_diff = if diff_ca < diff_cb { diff_ca } else { diff_cb };
    x64_mov_ri_opt(a, true, R11, min_diff);
    x64_cmp_rr(a, true, RDX, R11);
    x64_jcc(a, CC_A, fallback);

    // Stack frame size = n * 64 + 96 (includes 32-byte alignment + 64-byte header).
    x64_mov_rr(a, true, RDI, RCX);
    x64_shift_imm(a, true, 4, RDI, 6);
    x64_add_ri(a, true, RDI, 96);
    if has_stack_floor {
        x64_mov_rr(a, true, R11, RSP);
        x64_sub_rr(a, true, R11, RDI);
        x64_sub_ri(a, true, R11, XL_STACK_MARGIN + 256);
        x64_alu_rm(a, true, 0x3B, R11, R15, XL_FLOOR);
        x64_jcc(a, CC_B, fallback);
    }

    // Save borrowed GPRs (keep RBP, R12, R13, R15 untouched).
    x64_push(a, RBX);
    x64_push(a, R8);
    x64_push(a, R9);
    x64_push(a, R10);
    x64_push(a, RSI);
    x64_push(a, R14);
    x64_mov_rr(a, true, R11, RSP);
    x64_sub_rr(a, true, RSP, RDI);
    x64_alu_ri(a, true, 4, RSP, -32);

    // Stack header at [rsp+0..56], 32-byte aligned Bp at RBX = rsp + 64:
    // [rsp+0]=old_rsp, [rsp+8]=n, [rsp+16]=A, [rsp+24]=B, [rsp+32]=C, [rsp+40]=stride(n*8),
    // [rsp+48]=j_bytes, [rsp+56]=i_off
    x64_mov_mr(a, true, RSP, 0, R11);
    x64_mov_mr(a, true, RSP, 8, RCX);
    x64_lea_disp(a, RAX, R12, a_base as i32);
    x64_mov_mr(a, true, RSP, 16, RAX);
    x64_lea_disp(a, RAX, R12, b_base as i32);
    x64_mov_mr(a, true, RSP, 24, RAX);
    x64_lea_disp(a, RAX, R12, c_base as i32);
    x64_mov_mr(a, true, RSP, 32, RAX);
    x64_mov_rr(a, true, R9, RCX);
    x64_shift_imm(a, true, 4, R9, 3); // stride = n * 8
    x64_mov_mr(a, true, RSP, 40, R9);
    x64_lea_disp(a, RBX, RSP, 64);

    // Outer j loop (by 8 columns = 64 bytes): R10 = j_bytes
    x64_xor_rr(a, false, R10, R10);
    let j_loop = x64_new_label(a);
    let j_tail_check = x64_new_label(a);
    x64_bind(a, j_loop);
    x64_lea_disp(a, RAX, R10, 64);
    x64_cmp_rr(a, true, RAX, R9);
    x64_jcc(a, CC_A, j_tail_check);
    x64_mov_mr(a, true, RSP, 48, R10);

    // Pack B[0..n, j..j+8) -> Bp[0..n*8)
    x64_mov_rm(a, true, RDX, RSP, 24);
    x64_add_rr(a, true, RDX, R10); // src = B + j_bytes
    x64_mov_rr(a, true, R8, RBX);  // dst = Bp
    x64_mov_rm(a, true, RCX, RSP, 8); // k_cnt = n
    let pack_lp = x64_new_label(a);
    x64_bind(a, pack_lp);
    gemm_vmovupd_ld(a, 0, RDX, 0);
    gemm_vmovupd_ld(a, 1, RDX, 32);
    gemm_vmovapd_st(a, R8, 0, 0);
    gemm_vmovapd_st(a, R8, 1, 32);
    x64_add_rr(a, true, RDX, R9);
    x64_add_ri(a, true, R8, 64);
    x64_sub_ri(a, true, RCX, 1);
    x64_jcc(a, CC_NE, pack_lp);

    // Main i loop: 4 rows at a time. R14 = i (element index), R11 = i * stride
    x64_xor_rr(a, false, R14, R14);
    x64_xor_rr(a, false, R11, R11);
    let i4_loop = x64_new_label(a);
    let i1_check = x64_new_label(a);
    x64_bind(a, i4_loop);
    x64_lea_disp(a, RAX, R14, 4);
    x64_alu_rm(a, true, 0x3B, RAX, RSP, 8); // cmp rax, n
    x64_jcc(a, CC_A, i1_check);
    x64_mov_mr(a, true, RSP, 56, R11);

    // Load 4x8 C tile into ymm0..ymm7 using RDX, RCX, RDI, RSI as row pointers.
    x64_mov_rm(a, true, RDX, RSP, 32);
    x64_add_rr(a, true, RDX, R11);
    x64_add_rr(a, true, RDX, R10); // c0 = C + i*stride + j_bytes
    x64_lea_sib_w(a, true, RCX, RDX, R9);
    x64_lea_sib_w(a, true, RDI, RCX, R9);
    x64_lea_sib_w(a, true, RSI, RDI, R9);
    gemm_vmovupd_ld(a, 0, RDX, 0);  gemm_vmovupd_ld(a, 1, RDX, 32);
    gemm_vmovupd_ld(a, 2, RCX, 0);  gemm_vmovupd_ld(a, 3, RCX, 32);
    gemm_vmovupd_ld(a, 4, RDI, 0);  gemm_vmovupd_ld(a, 5, RDI, 32);
    gemm_vmovupd_ld(a, 6, RSI, 0);  gemm_vmovupd_ld(a, 7, RSI, 32);

    // Set a0..a3 in RDX, RCX, RDI, RSI; R8 = Bp; RAX = 0..n (k), keep n in R10 temporarily.
    x64_mov_rm(a, true, RDX, RSP, 16);
    x64_add_rr(a, true, RDX, R11);
    x64_lea_sib_w(a, true, RCX, RDX, R9);
    x64_lea_sib_w(a, true, RDI, RCX, R9);
    x64_lea_sib_w(a, true, RSI, RDI, R9);
    x64_mov_rr(a, true, R8, RBX);
    x64_mov_rm(a, true, R10, RSP, 8); // n
    x64_lea_disp(a, R11, R10, -1);    // n - 1 (R11 is reloaded from [rsp+56] after k loop)
    x64_xor_rr(a, false, RAX, RAX);

    let k4_loop2 = x64_new_label(a);
    let k4_tail = x64_new_label(a);
    let k4_done = x64_new_label(a);
    x64_align16(a);
    x64_bind(a, k4_loop2);
    // Step k+0
    gemm_vmovapd_ld(a, 8, R8, 0);
    gemm_vmovapd_ld(a, 9, R8, 32);
    gemm_vbcast_sib8(a, 10, RDX, RAX);
    gemm_vbcast_sib8(a, 11, RCX, RAX);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x59, 14, 11, 8);
    gemm_vpd_rrr(a, 0x59, 15, 11, 9);
    gemm_vpd_rrr(a, 0x58, 0, 0, 12);
    gemm_vpd_rrr(a, 0x58, 1, 1, 13);
    gemm_vpd_rrr(a, 0x58, 2, 2, 14);
    gemm_vpd_rrr(a, 0x58, 3, 3, 15);
    gemm_vbcast_sib8(a, 10, RDI, RAX);
    gemm_vbcast_sib8(a, 11, RSI, RAX);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x59, 14, 11, 8);
    gemm_vpd_rrr(a, 0x59, 15, 11, 9);
    gemm_vpd_rrr(a, 0x58, 4, 4, 12);
    gemm_vpd_rrr(a, 0x58, 5, 5, 13);
    gemm_vpd_rrr(a, 0x58, 6, 6, 14);
    gemm_vpd_rrr(a, 0x58, 7, 7, 15);
    // Step k+1
    gemm_vmovapd_ld(a, 8, R8, 64);
    gemm_vmovapd_ld(a, 9, R8, 96);
    gemm_vbcast_sib8_d(a, 10, RDX, RAX, 8);
    gemm_vbcast_sib8_d(a, 11, RCX, RAX, 8);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x59, 14, 11, 8);
    gemm_vpd_rrr(a, 0x59, 15, 11, 9);
    gemm_vpd_rrr(a, 0x58, 0, 0, 12);
    gemm_vpd_rrr(a, 0x58, 1, 1, 13);
    gemm_vpd_rrr(a, 0x58, 2, 2, 14);
    gemm_vpd_rrr(a, 0x58, 3, 3, 15);
    gemm_vbcast_sib8_d(a, 10, RDI, RAX, 8);
    gemm_vbcast_sib8_d(a, 11, RSI, RAX, 8);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x59, 14, 11, 8);
    gemm_vpd_rrr(a, 0x59, 15, 11, 9);
    gemm_vpd_rrr(a, 0x58, 4, 4, 12);
    gemm_vpd_rrr(a, 0x58, 5, 5, 13);
    gemm_vpd_rrr(a, 0x58, 6, 6, 14);
    gemm_vpd_rrr(a, 0x58, 7, 7, 15);
    x64_sub_ri(a, true, R8, -128);
    x64_add_ri(a, true, RAX, 2);
    x64_cmp_rr(a, true, RAX, R11);
    x64_jcc(a, CC_B, k4_loop2);
    x64_cmp_rr(a, true, RAX, R10);
    x64_jcc(a, CC_AE, k4_done);
    x64_bind(a, k4_tail);
    gemm_vmovapd_ld(a, 8, R8, 0);
    gemm_vmovapd_ld(a, 9, R8, 32);
    gemm_vbcast_sib8(a, 10, RDX, RAX);
    gemm_vbcast_sib8(a, 11, RCX, RAX);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x59, 14, 11, 8);
    gemm_vpd_rrr(a, 0x59, 15, 11, 9);
    gemm_vpd_rrr(a, 0x58, 0, 0, 12);
    gemm_vpd_rrr(a, 0x58, 1, 1, 13);
    gemm_vpd_rrr(a, 0x58, 2, 2, 14);
    gemm_vpd_rrr(a, 0x58, 3, 3, 15);
    gemm_vbcast_sib8(a, 10, RDI, RAX);
    gemm_vbcast_sib8(a, 11, RSI, RAX);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x59, 14, 11, 8);
    gemm_vpd_rrr(a, 0x59, 15, 11, 9);
    gemm_vpd_rrr(a, 0x58, 4, 4, 12);
    gemm_vpd_rrr(a, 0x58, 5, 5, 13);
    gemm_vpd_rrr(a, 0x58, 6, 6, 14);
    gemm_vpd_rrr(a, 0x58, 7, 7, 15);
    x64_bind(a, k4_done);

    // Store 4x8 C tile back.
    x64_mov_rm(a, true, R10, RSP, 48); // reload j_bytes
    x64_mov_rm(a, true, R11, RSP, 56); // reload i_off
    x64_mov_rm(a, true, RDX, RSP, 32);
    x64_add_rr(a, true, RDX, R11);
    x64_add_rr(a, true, RDX, R10);
    x64_lea_sib_w(a, true, RCX, RDX, R9);
    x64_lea_sib_w(a, true, RDI, RCX, R9);
    x64_lea_sib_w(a, true, RSI, RDI, R9);
    gemm_vmovupd_st(a, RDX, 0, 0);  gemm_vmovupd_st(a, RDX, 1, 32);
    gemm_vmovupd_st(a, RCX, 2, 0);  gemm_vmovupd_st(a, RCX, 3, 32);
    gemm_vmovupd_st(a, RDI, 4, 0);  gemm_vmovupd_st(a, RDI, 5, 32);
    gemm_vmovupd_st(a, RSI, 6, 0);  gemm_vmovupd_st(a, RSI, 7, 32);

    x64_add_ri(a, true, R14, 4);
    x64_lea_sib_scale_w(a, true, R11, R11, R9, 2); // i_off += 4 * stride
    x64_jmp(a, i4_loop);

    // Tail rows (1x8) for remaining i < n.
    let i1_done = x64_new_label(a);
    x64_bind(a, i1_check);
    x64_alu_rm(a, true, 0x3B, R14, RSP, 8);
    x64_jcc(a, CC_AE, i1_done);
    x64_mov_rm(a, true, RDX, RSP, 32);
    x64_add_rr(a, true, RDX, R11);
    x64_add_rr(a, true, RDX, R10);
    gemm_vmovupd_ld(a, 0, RDX, 0);
    gemm_vmovupd_ld(a, 1, RDX, 32);
    x64_mov_rm(a, true, RCX, RSP, 16);
    x64_add_rr(a, true, RCX, R11);
    x64_mov_rr(a, true, R8, RBX);
    x64_mov_rm(a, true, RSI, RSP, 8);
    x64_xor_rr(a, false, RAX, RAX);
    let k1_loop = x64_new_label(a);
    x64_bind(a, k1_loop);
    gemm_vmovapd_ld(a, 8, R8, 0);
    gemm_vmovapd_ld(a, 9, R8, 32);
    gemm_vbcast_sib8(a, 10, RCX, RAX);
    gemm_vpd_rrr(a, 0x59, 12, 10, 8);
    gemm_vpd_rrr(a, 0x59, 13, 10, 9);
    gemm_vpd_rrr(a, 0x58, 0, 0, 12);
    gemm_vpd_rrr(a, 0x58, 1, 1, 13);
    x64_add_ri(a, true, R8, 64);
    x64_add_ri(a, true, RAX, 1);
    x64_cmp_rr(a, true, RAX, RSI);
    x64_jcc(a, CC_B, k1_loop);
    gemm_vmovupd_st(a, RDX, 0, 0);
    gemm_vmovupd_st(a, RDX, 1, 32);
    x64_add_ri(a, true, R14, 1);
    x64_add_rr(a, true, R11, R9);
    x64_jmp(a, i1_check);

    x64_bind(a, i1_done);
    x64_add_ri(a, true, R10, 64);
    x64_jmp(a, j_loop);

    // Tail columns (scalar 1x1) for remaining j_bytes < stride.
    let gemm_done = x64_new_label(a);
    x64_bind(a, j_tail_check);
    x64_cmp_rr(a, true, R10, R9);
    x64_jcc(a, CC_AE, gemm_done);
    x64_xor_rr(a, false, R14, R14);
    x64_xor_rr(a, false, R11, R11);
    let ti_loop = x64_new_label(a);
    let ti_done = x64_new_label(a);
    x64_bind(a, ti_loop);
    x64_alu_rm(a, true, 0x3B, R14, RSP, 8);
    x64_jcc(a, CC_AE, ti_done);
    x64_mov_rm(a, true, RDX, RSP, 32);
    x64_add_rr(a, true, RDX, R11);
    x64_add_rr(a, true, RDX, R10); // &C[i, j]
    x64_sse_op_rm(a, 0xF2, 0x10, 0, RDX, 0); // movsd xmm0, [rdx]
    x64_mov_rm(a, true, RCX, RSP, 16);
    x64_add_rr(a, true, RCX, R11); // &A[i, 0]
    x64_mov_rm(a, true, R8, RSP, 24);
    x64_add_rr(a, true, R8, R10);  // &B[0, j]
    x64_mov_rm(a, true, RSI, RSP, 8); // n
    x64_xor_rr(a, false, RAX, RAX);
    let tk_loop = x64_new_label(a);
    x64_bind(a, tk_loop);
    // movsd xmm1, [rcx + rax*8]; mulsd xmm1, [r8]; addsd xmm0, xmm1
    a.code.append([0xf2, 0x0f, 0x10, 0x0c, 0xc1]); // movsd xmm1, [rcx+rax*8]
    x64_sse_op_rm(a, 0xF2, 0x59, 1, R8, 0);        // mulsd xmm1, [r8]
    x64_sse_op(a, 0xF2, 0x58, 0, 1);               // addsd xmm0, xmm1
    x64_add_rr(a, true, R8, R9);
    x64_add_ri(a, true, RAX, 1);
    x64_cmp_rr(a, true, RAX, RSI);
    x64_jcc(a, CC_B, tk_loop);
    x64_sse_op_rm(a, 0xF2, 0x11, 0, RDX, 0); // movsd [rdx], xmm0
    x64_add_ri(a, true, R14, 1);
    x64_add_rr(a, true, R11, R9);
    x64_jmp(a, ti_loop);
    x64_bind(a, ti_done);
    x64_add_ri(a, true, R10, 8);
    x64_jmp(a, j_tail_check);

    x64_bind(a, gemm_done);
    a.code.append([0xc5, 0xf8, 0x77]); // vzeroupper
    // Compute exact post-loop values before releasing frame:
    // RAX = n, RCX = ((n-1)*n)*8, R11 = *(u64*)(A + (n*n - 1)*8)
    x64_mov_rm(a, true, RAX, RSP, 8);  // n
    x64_mov_rm(a, true, RDX, RSP, 16); // A
    x64_mov_rm(a, true, RDI, RSP, 40); // stride = n * 8
    x64_lea_disp(a, RCX, RAX, -1);     // n - 1
    x64_imul_rr(a, true, RCX, RDI);    // (n - 1) * n * 8
    x64_add_rr(a, true, RDX, RCX);
    x64_add_rr(a, true, RDX, RDI);
    x64_mov_rm(a, true, R11, RDX, -8); // A[(n*n - 1)*8]
    x64_mov_rm(a, true, RSP, RSP, 0);  // restore old_rsp
    x64_pop(a, R14);
    x64_pop(a, RSI);
    x64_pop(a, R10);
    x64_pop(a, R9);
    x64_pop(a, R8);
    x64_pop(a, RBX);

    // Store exact final locals so the outer loop exits immediately on i >= n.
    sparse_store_local32(a, vs, offsets, i_loc, RAX);
    sparse_store_local32(a, vs, offsets, k_loc, RAX);
    sparse_store_local32(a, vs, offsets, j_loc, RAX);
    x64_lea_disp_w(a, false, RDX, RCX, a_base as i32);
    sparse_store_local32(a, vs, offsets, a_row, RDX);
    x64_lea_disp_w(a, false, RDX, RCX, b_base as i32);
    sparse_store_local32(a, vs, offsets, b_row, RDX);
    x64_lea_disp_w(a, false, RDX, RCX, c_base as i32);
    sparse_store_local32(a, vs, offsets, c_row, RDX);
    gemm_store_local64(a, vs, offsets, aik_loc, R11);

    x64_bind(a, fallback);
    for ii in 8 { vs_bound_kill(vs, lids[ii]); }
    return true;
}

// Prefix-accelerate counted 64-bit word multiplicative-XOR hash loops:
// h = (h ^ mem64[base + (i << 3)]) * prime64.
// Consumes up to limit - 1 so the final scalar iteration materializes temps.
fn x64_word_hash_loop(a: X64Asm&, vs: X64VState&, offsets: const i32[:], code: const wdec::Instruction[:], probe: bool = false) -> bool {
    if code.len < 22 || code[0].opcode != 0x03 || (code[0].u64_val as! i64) != -64 ||
       code[1].opcode != 0x20 || code[2].opcode != 0x20 || code[3].opcode != 0x4f ||
       code[4].opcode != 0x0d || code[4].a != 1 { return false; }
    let i_loc = code[1].a;
    let lim_loc = code[2].a;
    if i_loc == lim_loc { return false; }
    var p: i64 = 5;
    var base: u64 = 0;
    // base + (i << 3) or (i << 3) + base or (i << 3) with mem offset
    if code[p].opcode == 0x41 && code[p+1].opcode == 0x20 && code[p+1].a == i_loc &&
       code[p+2].opcode == 0x41 && code[p+2].a == 3 && code[p+3].opcode == 0x74 && code[p+4].opcode == 0x6a {
        base = code[p].a as u64;
        p += 5;
    } else if code[p].opcode == 0x20 && code[p].a == i_loc && code[p+1].opcode == 0x41 &&
              code[p+1].a == 3 && code[p+2].opcode == 0x74 {
        p += 3;
        if code[p].opcode == 0x41 && code[p+1].opcode == 0x6a {
            base = code[p].a as u64;
            p += 2;
        }
    } else { return false; }
    if p >= code.len { return false; }
    let ld = code[p];
    if (ld.opcode != 0x29 && ld.opcode != 0x2b) || ld.b != 0 { return false; }
    base += ld.u64_val;
    if base > 0x7fffffff { return false; }
    p += 1;
    if ld.opcode == 0x2b {
        if p >= code.len || code[p].opcode != 0xbd { return false; } // i64.reinterpret_f64
        p += 1;
    }
    var tmp_loc: i64 = -1;
    if p < code.len && code[p].opcode == 0x21 {
        tmp_loc = code[p].a as i64;
        p += 1;
    }
    if p + 12 > code.len { return false; }
    var h_loc: u32 = 0;
    if tmp_loc >= 0 {
        if code[p].opcode == 0x20 && code[p+1].opcode == 0x20 && code[p+1].a == (tmp_loc as u32) {
            h_loc = code[p].a;
            p += 2;
        } else if code[p].opcode == 0x20 && code[p].a == (tmp_loc as u32) && code[p+1].opcode == 0x20 {
            h_loc = code[p+1].a;
            p += 2;
        } else { return false; }
    } else {
        if code[p].opcode != 0x20 { return false; }
        h_loc = code[p].a;
        p += 1;
    }
    if p + 10 > code.len || code[p].opcode != 0x85 || code[p+1].opcode != 0x42 ||
       code[p+2].opcode != 0x7e || code[p+3].opcode != 0x21 || code[p+3].a != h_loc ||
       code[p+4].opcode != 0x20 || code[p+4].a != i_loc || code[p+5].opcode != 0x41 || code[p+5].a != 1 ||
       code[p+6].opcode != 0x6a || code[p+7].opcode != 0x21 || code[p+7].a != i_loc ||
       code[p+8].opcode != 0x0c || code[p+8].a != 0 || code[p+9].opcode != 0x0b { return false; }
    let prime = code[p+1].u64_val;
    if h_loc == i_loc || h_loc == lim_loc || (tmp_loc >= 0 && ((tmp_loc as u32) == i_loc || (tmp_loc as u32) == lim_loc || (tmp_loc as u32) == h_loc)) {
        return false;
    }
    if probe { return true; }
    if !vs_is_scalar_local(offsets, i_loc) || !vs_is_scalar_local(offsets, lim_loc) ||
       !vs_is_scalar_local(offsets, h_loc) || vs.min_mem0_bytes <= base { return false; }
    let cap = if vs.min_mem0_bytes > 0x7fffffff { 0x7fffffff as u64 } else { vs.min_mem0_bytes };

    let scalar = x64_new_label(a);
    let lp2 = x64_new_label(a);
    let tail1 = x64_new_label(a);
    let done = x64_new_label(a);
    sparse_load_local32(a, vs, offsets, RAX, i_loc);
    sparse_load_local32(a, vs, offsets, RCX, lim_loc);
    // Check base + lim*8 <= cap and lim >= 2 and i < lim - 1.
    x64_mov_ri_opt(a, true, R11, base);
    x64_lea_sib_scale_w(a, true, R11, R11, RCX, 3);
    x64_cmp_ri(a, true, R11, cap as i32);
    x64_jcc(a, CC_A, scalar);
    x64_sub_ri(a, false, RCX, 1);
    x64_jcc(a, CC_B, scalar);
    x64_cmp_rr(a, false, RAX, RCX);
    x64_jcc(a, CC_AE, scalar);

    gemm_load_local64(a, vs, offsets, RDX, h_loc);
    x64_mov_ri64(a, R11, prime);
    x64_lea_disp(a, RDI, R12, base as i32);

    x64_sub_ri(a, false, RCX, 1); // RCX = lim - 2 for 2x unrolled body
    x64_cmp_rr(a, false, RAX, RCX);
    x64_jcc(a, CC_AE, tail1);
    x64_align16(a);
    x64_bind(a, lp2);
    a.code.append([0x48, 0x33, 0x14, 0xc7]);       // xor rdx, [rdi+rax*8]
    x64_imul_rr(a, true, RDX, R11);
    a.code.append([0x48, 0x33, 0x54, 0xc7, 0x08]); // xor rdx, [rdi+rax*8+8]
    x64_imul_rr(a, true, RDX, R11);
    x64_add_ri(a, false, RAX, 2);
    x64_cmp_rr(a, false, RAX, RCX);
    x64_jcc(a, CC_B, lp2);

    x64_bind(a, tail1);
    x64_add_ri(a, false, RCX, 1); // restore lim - 1
    x64_cmp_rr(a, false, RAX, RCX);
    x64_jcc(a, CC_AE, done);
    a.code.append([0x48, 0x33, 0x14, 0xc7]);       // xor rdx, [rdi+rax*8]
    x64_imul_rr(a, true, RDX, R11);
    x64_add_ri(a, false, RAX, 1);

    x64_bind(a, done);
    gemm_store_local64(a, vs, offsets, h_loc, RDX);
    sparse_store_local32(a, vs, offsets, i_loc, RAX);
    x64_bind(a, scalar);
    vs_bound_kill(vs, i_loc);
    vs_bound_kill(vs, h_loc);
    return true;
}
