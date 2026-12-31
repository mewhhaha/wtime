namespace waot;

import std;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_vreg;

// General counted-loop bounds-check hoisting & AVX2 auto-vectorization for x86-64.
// Works for both memory32 and memory64, standalone and cdylib.
// Emits a pre-loop vectorized prefix before the scalar loop header; the original
// scalar loop handles short counts, remainder tails, final temp-local writes,
// and exact Wasm trap semantics (including slice bounds traps and OOB memory traps).

const VEC_NONE: u8 = 0;
const VEC_I64_SUM: u8 = 1;       // acc += sum_{k} i64.load(base_k + (i << scale) + off_k)
const VEC_I32_SUM: u8 = 2;       // acc += i32.load(base0 + (i << 2) + off0)
const VEC_I32_DOT: u8 = 3;       // acc += i32.load(addr0) * i32.load(addr1)
const VEC_F64_SUM: u8 = 4;       // acc += f64.load(addr0) (strict order)
const VEC_F64_DOT: u8 = 5;       // acc += f64.load(addr0) * f64.load(addr1) (strict order)
const VEC_F32_MAP: u8 = 6;       // x = f32.load(addr0); acc += pure_f32_expr(x) (strict order)
const VEC_I8_MAP: u8 = 7;        // mem8[dst(i)] = op(mem8[src0(i)], const/invar/src1(i))
const VEC_I32_MAP_STORE: u8 = 8; // mem32[dst(i)] = op(mem32[src0(i)], const/invar/src1(i))
const VEC_I64_MAP_STORE: u8 = 9; // mem64[dst(i)] = op(mem64[src0(i)], const/invar/src1(i))
const VEC_F32_MAP_STORE: u8 = 10;// memf32[dst(i)] = pure_f32_expr(memf32[src0..1(i)], consts/invars)
const VEC_F64_MAP_STORE: u8 = 11;// memf64[dst(i)] = pure_f64_expr(memf64[src0..1(i)], consts/invars)

const VFP_LOAD0: u8 = 1;
const VFP_LOAD1: u8 = 2;
const VFP_CONST: u8 = 3;
const VFP_LOCAL: u8 = 4;
const VFP_ADD: u8 = 5;
const VFP_SUB: u8 = 6;
const VFP_MUL: u8 = 7;
const VFP_DIV: u8 = 8;

struct VecFpTok {
    kind: u8 = 0,
    idx: u8 = 0,
}

struct VecAddr {
    has_base: bool = false,
    base_loc: u32 = 0,
    scale: u8 = 0,
    off: u64 = 0,
}

// Intra-loop symbolic local binding (from inlined param copies / precomputed ptr temps).
const VB_NONE: u8 = 0;
const VB_IV: u8 = 1;
const VB_CONST: u8 = 2;
const VB_LOCAL: u8 = 3;
const VB_ADDR: u8 = 4;

struct VecBind {
    loc: u32 = 0,
    kind: u8 = VB_NONE,
    val: u64 = 0,
    ref_loc: u32 = 0,
    addr: VecAddr = VecAddr {},
}

struct VecLoopPlan {
    kind: u8 = VEC_NONE,
    iv64: bool = false,
    cursor: u32 = 0,
    limit_is_const: bool = false,
    limit_loc: u32 = 0,
    limit_const: u64 = 0,
    has_guard: bool = false,
    guard_is_const: bool = false,
    guard_loc: u32 = 0,
    guard_const: u64 = 0,
    acc: u32 = 0,
    elem_loc: i32 = -1,
    nloads: i64 = 0,
    loads: VecAddr[4] = [VecAddr {}, VecAddr {}, VecAddr {}, VecAddr {}],
    expr_start: i64 = 0,
    expr_end: i64 = 0,
    // Elementwise store-loop metadata
    has_binds: bool = false,
    dst_addr: VecAddr = VecAddr {},
    map_op: u16 = 0, // 0 = copy, else add/sub/mul/and/or/xor
    rhs_is_stream: bool = false,
    rhs_is_const: bool = false,
    rhs_const: u64 = 0,
    rhs_loc: u32 = 0,
    const_on_lhs: bool = false,
    fp_ntoks: i64 = 0,
    fp_toks: VecFpTok[32] = [VecFpTok {}; 32],
    fp_nconsts: i64 = 0,
    fp_consts: u64[4] = [0; 4],
    fp_nlocs: i64 = 0,
    fp_locs: u32[4] = [0; 4],
}

fn vec_vex3(a: X64Asm&, r: u8, x: u8, b: u8, map: u8, w: u8, vvvv: u8, l: u8, pp: u8, op: u8) {
    let b1: u8 = ((if r != 0 { 0 } else { 1 }) << 7)
        | ((if x != 0 { 0 } else { 1 }) << 6)
        | ((if b != 0 { 0 } else { 1 }) << 5)
        | (map & 31);
    let b2: u8 = ((w & 1) << 7) | (((~vvvv) & 15) << 3) | ((l & 1) << 2) | (pp & 3);
    a.code.push(0xC4);
    a.code.push(b1);
    a.code.push(b2);
    a.code.push(op);
}

fn vec_ymm_rrr(a: X64Asm&, map: u8, pp: u8, op: u8, yd: u8, yv: u8, ys: u8) {
    vec_vex3(a, yd >> 3, 0, ys >> 3, map, 0, yv, 1, pp, op);
    x64_modrm_reg(a, yd, ys);
}

fn vec_xmm_rrr(a: X64Asm&, map: u8, pp: u8, op: u8, xd: u8, xv: u8, xs: u8) {
    vec_vex3(a, xd >> 3, 0, xs >> 3, map, 0, xv, 0, pp, op);
    x64_modrm_reg(a, xd, xs);
}

fn vec_ymm_rm(a: X64Asm&, map: u8, pp: u8, op: u8, yd: u8, yv: u8, base: u8, disp: i32) {
    vec_vex3(a, yd >> 3, 0, base >> 3, map, 0, yv, 1, pp, op);
    x64_modrm_disp(a, yd, base, disp);
}

fn vec_vpxor_zero(a: X64Asm&, y: u8) { vec_ymm_rrr(a, 1, 1, 0xEF, y, y, y); }
fn vec_vmovdqu_ld(a: X64Asm&, yd: u8, base: u8, disp: i32) { vec_ymm_rm(a, 1, 2, 0x6F, yd, 0, base, disp); }
fn vec_vmovdqu_st(a: X64Asm&, base: u8, disp: i32, ys: u8) { vec_ymm_rm(a, 1, 2, 0x7F, ys, 0, base, disp); }
fn vec_vpaddq_rm(a: X64Asm&, yd: u8, yv: u8, base: u8, disp: i32) { vec_ymm_rm(a, 1, 1, 0xD4, yd, yv, base, disp); }
fn vec_vpaddq_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 1, 0xD4, yd, yv, ys); }
fn vec_vpaddd_rm(a: X64Asm&, yd: u8, yv: u8, base: u8, disp: i32) { vec_ymm_rm(a, 1, 1, 0xFE, yd, yv, base, disp); }
fn vec_vpaddd_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 1, 0xFE, yd, yv, ys); }
fn vec_vpmulld_rm(a: X64Asm&, yd: u8, yv: u8, base: u8, disp: i32) { vec_ymm_rm(a, 2, 1, 0x40, yd, yv, base, disp); }
fn vec_vmovupd_ld(a: X64Asm&, yd: u8, base: u8, disp: i32) { vec_ymm_rm(a, 1, 1, 0x10, yd, 0, base, disp); }
fn vec_vmovupd_st(a: X64Asm&, base: u8, disp: i32, ys: u8) { vec_ymm_rm(a, 1, 1, 0x11, ys, 0, base, disp); }
fn vec_vmulpd_rm(a: X64Asm&, yd: u8, yv: u8, base: u8, disp: i32) { vec_ymm_rm(a, 1, 1, 0x59, yd, yv, base, disp); }
fn vec_vaddpd_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 1, 0x58, yd, yv, ys); }
fn vec_vsubpd_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 1, 0x5C, yd, yv, ys); }
fn vec_vmulpd_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 1, 0x59, yd, yv, ys); }
fn vec_vdivpd_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 1, 0x5E, yd, yv, ys); }
fn vec_vmovups_ld(a: X64Asm&, yd: u8, base: u8, disp: i32) { vec_ymm_rm(a, 1, 0, 0x10, yd, 0, base, disp); }
fn vec_vmovups_st(a: X64Asm&, base: u8, disp: i32, ys: u8) { vec_ymm_rm(a, 1, 0, 0x11, ys, 0, base, disp); }
fn vec_vpbroadcastb(a: X64Asm&, yd: u8, xs: u8) { vec_ymm_rrr(a, 2, 1, 0x78, yd, 0, xs); }
fn vec_vpbroadcastd(a: X64Asm&, yd: u8, xs: u8) { vec_ymm_rrr(a, 2, 1, 0x58, yd, 0, xs); }
fn vec_vpbroadcastq(a: X64Asm&, yd: u8, xs: u8) { vec_ymm_rrr(a, 2, 1, 0x59, yd, 0, xs); }
fn vec_vbroadcastss_reg(a: X64Asm&, yd: u8, xs: u8) { vec_ymm_rrr(a, 2, 1, 0x18, yd, 0, xs); }
fn vec_vbroadcastsd_reg(a: X64Asm&, yd: u8, xs: u8) { vec_ymm_rrr(a, 2, 1, 0x19, yd, 0, xs); }
fn vec_vbroadcastsd_rip(a: X64Asm&, yd: u8, ro_off: i64) {
    vec_vex3(a, yd >> 3, 0, 0, 2, 0, 0, 1, 1, 0x19);
    a.code.push(((yd & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    binary::write_i32le(a.code, 0);
}

fn vec_emit_int_ymm_rrr(a: X64Asm&, elem_bytes: i64, op: u16, yd: u8, yv: u8, ys: u8) {
    if op == 0x6A || op == 0x7C {
        let code: u8 = if elem_bytes == 1 { 0xFC } else if elem_bytes == 4 { 0xFE } else { 0xD4 };
        vec_ymm_rrr(a, 1, 1, code, yd, yv, ys);
    } else if op == 0x6B || op == 0x7D {
        let code: u8 = if elem_bytes == 1 { 0xF8 } else if elem_bytes == 4 { 0xFA } else { 0xFB };
        vec_ymm_rrr(a, 1, 1, code, yd, yv, ys);
    } else if op == 0x6C {
        vec_ymm_rrr(a, 2, 1, 0x40, yd, yv, ys);
    } else if op == 0x71 || op == 0x83 {
        vec_ymm_rrr(a, 1, 1, 0xDB, yd, yv, ys);
    } else if op == 0x72 || op == 0x84 {
        vec_ymm_rrr(a, 1, 1, 0xEB, yd, yv, ys);
    } else {
        vec_ymm_rrr(a, 1, 1, 0xEF, yd, yv, ys);
    }
}

fn vec_emit_int_ymm_rm(a: X64Asm&, elem_bytes: i64, op: u16, yd: u8, yv: u8, base: u8, disp: i32) {
    if op == 0x6A || op == 0x7C {
        let code: u8 = if elem_bytes == 1 { 0xFC } else if elem_bytes == 4 { 0xFE } else { 0xD4 };
        vec_ymm_rm(a, 1, 1, code, yd, yv, base, disp);
    } else if op == 0x6B || op == 0x7D {
        let code: u8 = if elem_bytes == 1 { 0xF8 } else if elem_bytes == 4 { 0xFA } else { 0xFB };
        vec_ymm_rm(a, 1, 1, code, yd, yv, base, disp);
    } else if op == 0x6C {
        vec_ymm_rm(a, 2, 1, 0x40, yd, yv, base, disp);
    } else if op == 0x71 || op == 0x83 {
        vec_ymm_rm(a, 1, 1, 0xDB, yd, yv, base, disp);
    } else if op == 0x72 || op == 0x84 {
        vec_ymm_rm(a, 1, 1, 0xEB, yd, yv, base, disp);
    } else {
        vec_ymm_rm(a, 1, 1, 0xEF, yd, yv, base, disp);
    }
}
fn vec_vmulps_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 0, 0x59, yd, yv, ys); }
fn vec_vaddps_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 0, 0x58, yd, yv, ys); }
fn vec_vsubps_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 0, 0x5C, yd, yv, ys); }
fn vec_vdivps_rr(a: X64Asm&, yd: u8, yv: u8, ys: u8) { vec_ymm_rrr(a, 1, 0, 0x5E, yd, yv, ys); }
fn vec_vaddsd_rr(a: X64Asm&, xd: u8, xv: u8, xs: u8) { vec_xmm_rrr(a, 1, 3, 0x58, xd, xv, xs); }
fn vec_vaddss_rr(a: X64Asm&, xd: u8, xv: u8, xs: u8) { vec_xmm_rrr(a, 1, 2, 0x58, xd, xv, xs); }
fn vec_vunpckhpd_rr(a: X64Asm&, xd: u8, xv: u8, xs: u8) { vec_xmm_rrr(a, 1, 1, 0x15, xd, xv, xs); }
fn vec_vpaddq_xmm(a: X64Asm&, xd: u8, xv: u8, xs: u8) { vec_xmm_rrr(a, 1, 1, 0xD4, xd, xv, xs); }
fn vec_vpaddd_xmm(a: X64Asm&, xd: u8, xv: u8, xs: u8) { vec_xmm_rrr(a, 1, 1, 0xFE, xd, xv, xs); }

fn vec_vpshufd(a: X64Asm&, xd: u8, xs: u8, imm: u8) {
    vec_vex3(a, xd >> 3, 0, xs >> 3, 1, 0, 0, 0, 1, 0x70);
    x64_modrm_reg(a, xd, xs);
    a.code.push(imm);
}

fn vec_vextracti128_hi(a: X64Asm&, xd: u8, ys: u8) {
    vec_vex3(a, ys >> 3, 0, xd >> 3, 3, 0, 0, 1, 1, 0x39);
    x64_modrm_reg(a, ys, xd);
    a.code.push(1);
}

fn vec_vextractf128_hi(a: X64Asm&, xd: u8, ys: u8) {
    vec_vex3(a, ys >> 3, 0, xd >> 3, 3, 0, 0, 1, 1, 0x19);
    x64_modrm_reg(a, ys, xd);
    a.code.push(1);
}

fn vec_vbroadcastss_rip(a: X64Asm&, yd: u8, ro_off: i64) {
    vec_vex3(a, yd >> 3, 0, 0, 2, 0, 0, 1, 1, 0x18);
    a.code.push(((yd & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    binary::write_i32le(a.code, 0);
}

fn vec_vzeroupper(a: X64Asm&) { a.code.append([0xC5, 0xF8, 0x77]); }

fn vec_load_gp(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], w64: bool, dst: u8, loc: u32, rdi_off: i32 = -1, r11_off: i32 = -1) {
    let lr = vs.local_reg[loc];
    if lr >= 0 {
        let sr = lr as! u8;
        if sr == RDI && rdi_off >= 0 { x64_mov_rm(a, w64, dst, RSP, rdi_off); }
        else if sr == R11 && r11_off >= 0 { x64_mov_rm(a, w64, dst, RSP, r11_off); }
        else if !w64 || dst != sr { x64_mov_rr(a, w64, dst, sr); }
    } else {
        x64_mov_rm(a, w64, dst, RBP, vs_ldisp(vs, offsets, loc));
    }
}

fn vec_store_gp(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], w64: bool, loc: u32, src: u8, rdi_off: i32 = -1, r11_off: i32 = -1) {
    let lr = vs.local_reg[loc];
    if lr >= 0 {
        let dr = lr as! u8;
        if dr == RDI && rdi_off >= 0 {
            if !w64 { x64_mov_rr(a, false, src, src); }
            x64_mov_mr(a, true, RSP, rdi_off, src);
        } else if dr == R11 && r11_off >= 0 {
            if !w64 { x64_mov_rr(a, false, src, src); }
            x64_mov_mr(a, true, RSP, r11_off, src);
        } else if !w64 || dr != src {
            x64_mov_rr(a, w64, dr, src);
        }
    } else {
        x64_mov_mr(a, w64, RBP, vs_ldisp(vs, offsets, loc), src);
    }
}

fn vec_load_fp(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], is64: bool, dst_x: u8, loc: u32, rdi_off: i32 = -1, r11_off: i32 = -1) {
    let flr = if (loc as i64) < vs.flocal_reg.len { vs.flocal_reg[loc] } else { -1 };
    if flr >= 0 {
        let sx = flr as! u8;
        if dst_x != sx {
            if is64 { x64_sse_op(a, 0xF2, 0x10, dst_x, sx); }
            else { x64_sse_op(a, 0xF3, 0x10, dst_x, sx); }
        }
        return;
    }
    let lr = vs.local_reg[loc];
    if lr >= 0 {
        let sr = lr as! u8;
        if sr == RDI && rdi_off >= 0 {
            if is64 { x64_movsd_rm(a, dst_x, RSP, rdi_off); }
            else { x64_movss_rm(a, dst_x, RSP, rdi_off); }
        } else if sr == R11 && r11_off >= 0 {
            if is64 { x64_movsd_rm(a, dst_x, RSP, r11_off); }
            else { x64_movss_rm(a, dst_x, RSP, r11_off); }
        } else {
            if is64 { x64_movq_xmm_gpr(a, dst_x, sr); }
            else { x64_movd_xmm_gpr(a, dst_x, sr); }
        }
    } else {
        if is64 { x64_movsd_rm(a, dst_x, RBP, vs_ldisp(vs, offsets, loc)); }
        else { x64_movss_rm(a, dst_x, RBP, vs_ldisp(vs, offsets, loc)); }
    }
}

fn vec_store_fp(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], is64: bool, loc: u32, src_x: u8, rdi_off: i32 = -1, r11_off: i32 = -1) {
    let flr = if (loc as i64) < vs.flocal_reg.len { vs.flocal_reg[loc] } else { -1 };
    if flr >= 0 {
        let dx = flr as! u8;
        if dx != src_x {
            if is64 { x64_sse_op(a, 0xF2, 0x10, dx, src_x); }
            else { x64_sse_op(a, 0xF3, 0x10, dx, src_x); }
        }
        return;
    }
    let lr = vs.local_reg[loc];
    if lr >= 0 {
        let dr = lr as! u8;
        if dr == RDI && rdi_off >= 0 {
            if is64 { x64_movsd_mr(a, RSP, rdi_off, src_x); }
            else { x64_movss_mr(a, RSP, rdi_off, src_x); }
        } else if dr == R11 && r11_off >= 0 {
            if is64 { x64_movsd_mr(a, RSP, r11_off, src_x); }
            else { x64_movss_mr(a, RSP, r11_off, src_x); }
        } else {
            if is64 { x64_movq_gpr_xmm(a, dr, src_x); }
            else { x64_movd_gpr_xmm(a, dr, src_x); }
        }
    } else {
        if is64 { x64_movsd_mr(a, RBP, vs_ldisp(vs, offsets, loc), src_x); }
        else { x64_movss_mr(a, RBP, vs_ldisp(vs, offsets, loc), src_x); }
    }
}

fn vec_is_const_op(ins: const wdec::Instruction&, is64: bool) -> bool, u64 {
    if is64 && ins.opcode == 0x42 { return true, ins.u64_val; }
    if !is64 && ins.opcode == 0x41 { return true, ins.a as u64; }
    return false, 0;
}

fn vec_bind_find(binds: const VecBind[8]&, nbinds: i64, loc: u32) -> i64 {
    var i = nbinds - 1;
    while i >= 0 {
        if binds[i].loc == loc { return i; }
        i -= 1;
    }
    return -1;
}

fn vec_bind_put(binds: VecBind[8]&, nbinds: i64&, b: VecBind) -> bool {
    for i in 0..nbinds {
        if binds[i].loc == b.loc {
            binds[i] = b;
            return true;
        }
    }
    if nbinds >= 8 { return false; }
    binds[nbinds] = b;
    nbinds += 1;
    return true;
}

fn vec_is_iv(ins: const wdec::Instruction&, iv: u32, binds: const VecBind[8]&, nbinds: i64) -> bool {
    if ins.opcode != 0x20 { return false; }
    if ins.a == iv { return true; }
    let bi = vec_bind_find(binds, nbinds, ins.a);
    return bi >= 0 && binds[bi].kind == VB_IV;
}

// Resolve an operand (const or local.get, possibly through an intra-loop alias) to (kind, const_val, base_loc).
// kind: 0 = invalid, 1 = const, 2 = invariant local.
fn vec_resolve_invar(
    ins: const wdec::Instruction&,
    iv: u32,
    is64: bool,
    binds: const VecBind[8]&,
    nbinds: i64,
) -> u8, u64, u32 {
    let okc, cv = vec_is_const_op(ins, is64);
    if okc { return 1, cv, 0; }
    if ins.opcode == 0x20 {
        if ins.a == iv { return 0, 0, 0; }
        let bi = vec_bind_find(binds, nbinds, ins.a);
        if bi >= 0 {
            if binds[bi].kind == VB_CONST { return 1, binds[bi].val, 0; }
            if binds[bi].kind == VB_LOCAL { return 2, 0, binds[bi].ref_loc; }
            return 0, 0, 0;
        }
        return 2, 0, ins.a;
    }
    return 0, 0, 0;
}

// Parse an affine address expression `addr(i)` ending before a load or local.set:
fn vec_parse_addr(
    code: const wdec::Instruction[:],
    pos: i64&,
    end: i64,
    iv: u32,
    addr64: bool,
    binds: const VecBind[8]&,
    nbinds: i64,
    allow_s0: bool = false,
) -> VecAddr, bool {
    let start = pos;
    let shl_op: u16 = if addr64 { 0x86 } else { 0x74 };
    let add_op: u16 = if addr64 { 0x7C } else { 0x6A };
    if pos >= end { return VecAddr {}, false; }

    // Case 1: precomputed affine pointer temp `local.get $p`
    if code[pos].opcode == 0x20 {
        let bi = vec_bind_find(binds, nbinds, code[pos].a);
        if bi >= 0 && binds[bi].kind == VB_ADDR {
            pos += 1;
            var out = binds[bi].addr;
            if pos + 1 < end && code[pos + 1].opcode == add_op {
                let rk, rv, _ = vec_resolve_invar(code[pos], iv, addr64, binds, nbinds);
                if rk == 1 && rv <= 0x7FFFFFFF && out.off + rv <= 0x7FFFFFFF {
                    out.off += rv;
                    pos += 2;
                }
            }
            return out, true;
        }
    }

    // Case 2: `iv; const S; shl` optionally followed by `+ base` or `+ const`
    if pos + 2 < end && vec_is_iv(code[pos], iv, binds, nbinds) && code[pos + 2].opcode == shl_op {
        let oks, sv = vec_is_const_op(code[pos + 1], addr64);
        if oks && sv <= 5 {
            var out = VecAddr { scale: sv as! u8, .. };
            pos += 3;
            if pos + 1 < end && code[pos + 1].opcode == add_op {
                let rk, rv, rl = vec_resolve_invar(code[pos], iv, addr64, binds, nbinds);
                if rk == 1 && rv <= 0x7FFFFFFF {
                    out.off += rv;
                    pos += 2;
                } else if rk == 2 {
                    out.has_base = true;
                    out.base_loc = rl;
                    pos += 2;
                }
            }
            return out, true;
        }
    }

    // Case 3: `base_local_or_const; iv; const S; shl; add`
    if pos + 4 < end && vec_is_iv(code[pos + 1], iv, binds, nbinds)
        && code[pos + 3].opcode == shl_op && code[pos + 4].opcode == add_op {
        let oks, sv = vec_is_const_op(code[pos + 2], addr64);
        if oks && sv <= 5 {
            let rk, rv, rl = vec_resolve_invar(code[pos], iv, addr64, binds, nbinds);
            if rk == 1 && rv <= 0x7FFFFFFF {
                pos += 5;
                return VecAddr { scale: sv as! u8, off: rv, .. }, true;
            }
            if rk == 2 {
                pos += 5;
                return VecAddr { has_base: true, base_loc: rl, scale: sv as! u8, .. }, true;
            }
        }
    }

    if allow_s0 {
        // Case 4: `iv` optionally followed by `invar; add`
        if vec_is_iv(code[pos], iv, binds, nbinds) {
            var out = VecAddr { scale: 0, .. };
            pos += 1;
            if pos + 1 < end && code[pos + 1].opcode == add_op {
                let rk, rv, rl = vec_resolve_invar(code[pos], iv, addr64, binds, nbinds);
                if rk == 1 && rv <= 0x7FFFFFFF {
                    out.off += rv;
                    pos += 2;
                } else if rk == 2 {
                    out.has_base = true;
                    out.base_loc = rl;
                    pos += 2;
                }
            }
            return out, true;
        }
        // Case 5: `base_local_or_const; iv; add`
        if pos + 2 < end && vec_is_iv(code[pos + 1], iv, binds, nbinds) && code[pos + 2].opcode == add_op {
            let rk, rv, rl = vec_resolve_invar(code[pos], iv, addr64, binds, nbinds);
            if rk == 1 && rv <= 0x7FFFFFFF {
                pos += 3;
                return VecAddr { scale: 0, off: rv, .. }, true;
            }
            if rk == 2 {
                pos += 3;
                return VecAddr { has_base: true, base_loc: rl, scale: 0, .. }, true;
            }
        }
    }

    pos = start;
    return VecAddr {}, false;
}

fn vec_addr_eq(x: VecAddr, y: VecAddr) -> bool {
    return x.has_base == y.has_base && (!x.has_base || x.base_loc == y.base_loc)
        && x.scale == y.scale && x.off == y.off;
}

fn vec_loc_mutated(code: const wdec::Instruction[:], loop_end: i64, loc: u32) -> bool {
    for p in 1..loop_end {
        let op = code[p].opcode;
        if (op == 0x21 || op == 0x22) && code[p].a == loc { return true; }
    }
    return false;
}

fn vec_parse_load(
    code: const wdec::Instruction[:],
    pos: i64&,
    end: i64,
    iv: u32,
    addr64: bool,
    binds: const VecBind[8]&,
    nbinds: i64,
    load_op: u16,
    allow_s0: bool = false,
) -> VecAddr, bool {
    let start = pos;
    let addr, ok = vec_parse_addr(code, pos, end, iv, addr64, binds, nbinds, allow_s0);
    if !ok || pos >= end { pos = start; return VecAddr {}, false; }
    let li = code[pos];
    let op_ok = if load_op == 0x2D { li.opcode == 0x2C || li.opcode == 0x2D } else { li.opcode == load_op };
    if !op_ok || li.b != 0 || li.u64_val > 0x7FFFFFFF {
        pos = start;
        return VecAddr {}, false;
    }
    var out = addr;
    if out.off + li.u64_val > 0x7FFFFFFF { pos = start; return VecAddr {}, false; }
    out.off += li.u64_val;
    pos += 1;
    return out, true;
}

fn vec_parse_i64_load_sum(
    code: const wdec::Instruction[:],
    pos: i64&,
    end: i64,
    iv: u32,
    addr64: bool,
    binds: const VecBind[8]&,
    nbinds: i64,
    out_loads: VecAddr[4]&,
    nloads: i64&,
) -> bool {
    let start = pos;
    var depth: i64 = 0;
    var cnt: i64 = 0;
    var p = pos;
    while p < end {
        if code[p].opcode == 0x7C {
            if depth < 2 { break; }
            depth -= 1;
            p += 1;
            continue;
        }
        if cnt < 4 {
            var tp = p;
            let la, ok = vec_parse_load(code, tp, end, iv, addr64, binds, nbinds, 0x29);
            if ok {
                out_loads[cnt] = la;
                cnt += 1;
                depth += 1;
                p = tp;
                continue;
            }
        }
        break;
    }
    if cnt >= 1 && depth == 1 {
        pos = p;
        nloads = cnt;
        return true;
    }
    pos = start;
    return false;
}

// Check if `code[es..ee]` is a pure f32 expression using only `local.get $x`, `f32.const`,
// and `f32.add/sub/mul/div` with stack height 0 -> 1 and at most 2 owned intermediate YMMs live.
fn vec_check_f32_expr(code: const wdec::Instruction[:], es: i64, ee: i64, xloc: u32) -> bool {
    if es >= ee || ee - es > 32 { return false; }
    var own_stk: bool[8] = [false; 8];
    var h: i64 = 0;
    var owned_live: i64 = 0;
    for p in es..ee {
        let ins = code[p];
        let op = ins.opcode;
        if (op == 0x20 && ins.a == xloc) || op == 0x43 {
            if h >= 8 { return false; }
            own_stk[h] = false;
            h += 1;
        } else if op == 0x92 || op == 0x93 || op == 0x94 || op == 0x95 {
            if h < 2 { return false; }
            let ro = own_stk[h - 1];
            let lo = own_stk[h - 2];
            h -= 2;
            if lo && ro { owned_live -= 1; }
            else if !lo && !ro { owned_live += 1; }
            if owned_live > 2 { return false; }
            own_stk[h] = true;
            h += 1;
        } else {
            return false;
        }
    }
    return h == 1;
}

// Consume any prefix of intra-loop temp/alias `local.set` bindings and/or an optional slice guard
// `if (iv >=u bound) unreachable end`. Stops as soon as the next instruction is not a binding/guard.
fn vec_consume_prefix(
    code: const wdec::Instruction[:],
    pos: i64&,
    end: i64,
    cursor: u32,
    iv64: bool,
    forbidden0: i32,
    forbidden1: i32,
    binds: VecBind[8]&,
    nbinds: i64&,
    has_guard: bool&,
    guard_is_const: bool&,
    guard_loc: u32&,
    guard_const: u64&,
) {
    let ge_op: u16 = if iv64 { 0x5A } else { 0x4F };
    loop {
        if pos >= end { break; }
        // Optional slice bounds guard: `iv; bound; ge_u; if (void); unreachable; end`
        if !has_guard && pos + 5 < end && vec_is_iv(code[pos], cursor, binds, nbinds)
            && code[pos + 2].opcode == ge_op
            && code[pos + 3].opcode == 0x04 && (code[pos + 3].u64_val as! i64) == -64
            && code[pos + 4].opcode == 0x00 && code[pos + 5].opcode == 0x0B {
            let rk, rv, rl = vec_resolve_invar(code[pos + 1], cursor, iv64, binds, nbinds);
            if rk == 1 {
                has_guard = true;
                guard_is_const = true;
                guard_const = rv;
                pos += 6;
                continue;
            }
            if rk == 2 && (rl as i32) != forbidden0 && (rl as i32) != forbidden1 {
                has_guard = true;
                guard_is_const = false;
                guard_loc = rl;
                pos += 6;
                continue;
            }
        }
        // Simple local binding: `(const | local.get); local.set $t`
        if pos + 1 < end && code[pos + 1].opcode == 0x21 {
            let tloc = code[pos + 1].a;
            if tloc != cursor && (tloc as i32) != forbidden0 && (tloc as i32) != forbidden1 {
                if vec_is_iv(code[pos], cursor, binds, nbinds) {
                    if vec_bind_put(binds, nbinds, VecBind { loc: tloc, kind: VB_IV, .. }) {
                        pos += 2;
                        continue;
                    }
                } else {
                    let rk, rv, rl = vec_resolve_invar(code[pos], cursor, iv64, binds, nbinds);
                    if rk == 1 {
                        if vec_bind_put(binds, nbinds, VecBind { loc: tloc, kind: VB_CONST, val: rv, .. }) {
                            pos += 2;
                            continue;
                        }
                    } else if rk == 2 && (rl as i32) != forbidden0 {
                        if vec_bind_put(binds, nbinds, VecBind { loc: tloc, kind: VB_LOCAL, ref_loc: rl, .. }) {
                            pos += 2;
                            continue;
                        }
                    }
                }
            }
        }
        // Affine address temp: `addr_expr; local.set $p`
        {
            var tp = pos;
            let pa, okp = vec_parse_addr(code, tp, end, cursor, iv64, binds, nbinds);
            if okp && tp < end && code[tp].opcode == 0x21 {
                let tloc = code[tp].a;
                if tloc != cursor && (tloc as i32) != forbidden0 && (tloc as i32) != forbidden1 {
                    if vec_bind_put(binds, nbinds, VecBind { loc: tloc, kind: VB_ADDR, addr: pa, .. }) {
                        pos = tp + 1;
                        continue;
                    }
                }
            }
        }
        break;
    }
}

fn vec_parse_fp_store_expr(
    m: const wdec::Module&,
    bi: i64,
    code: const wdec::Instruction[:],
    es: i64,
    ee: i64,
    loop_end: i64,
    iv: u32,
    addr64: bool,
    is64: bool,
    binds: const VecBind[8]&,
    nbinds: i64,
    plan: VecLoopPlan&,
) -> bool {
    let load_op: u16 = if is64 { 0x2B } else { 0x2A };
    let const_op: u16 = if is64 { 0x44 } else { 0x43 };
    let add_op: u16 = if is64 { 0xA0 } else { 0x92 };
    let req_scale: u8 = if is64 { 3 } else { 2 };
    let req_kind = if is64 { wtype::ValKind.F64 } else { wtype::ValKind.F32 };
    let fn_ty = m.subtypes[m.functions[bi]];
    let nparams = fn_ty.len1;
    let body = m.bodies[bi];

    var own_stk: bool[8] = [false; 8];
    var h: i64 = 0;
    var owned_live: i64 = 0;
    var p = es;
    plan.nloads = 0;
    plan.fp_ntoks = 0;
    plan.fp_nconsts = 0;
    plan.fp_nlocs = 0;

    while p < ee {
        if plan.fp_ntoks >= 32 { return false; }
        // Try affine load stream first.
        var tp = p;
        let la, ok_l = vec_parse_load(code, tp, ee, iv, addr64, binds, nbinds, load_op, false);
        if ok_l && la.scale == req_scale {
            if la.has_base && vec_loc_mutated(code, loop_end, la.base_loc) { return false; }
            var si: i64 = -1;
            for k in 0..plan.nloads {
                if vec_addr_eq(plan.loads[k], la) { si = k; break; }
            }
            if si < 0 {
                if plan.nloads >= 2 { return false; }
                si = plan.nloads;
                plan.loads[si] = la;
                plan.nloads += 1;
            }
            if h >= 8 { return false; }
            own_stk[h] = false;
            h += 1;
            plan.fp_toks[plan.fp_ntoks] = VecFpTok { kind: if si == 0 { VFP_LOAD0 } else { VFP_LOAD1 }, idx: si as! u8 };
            plan.fp_ntoks += 1;
            p = tp;
            continue;
        }
        let ins = code[p];
        let op = ins.opcode;
        if op == const_op {
            let bits = if is64 { ins.u64_val } else { ins.a as u64 };
            var ci: i64 = -1;
            for k in 0..plan.fp_nconsts {
                if plan.fp_consts[k] == bits { ci = k; break; }
            }
            if ci < 0 {
                if plan.fp_nconsts >= 4 { return false; }
                ci = plan.fp_nconsts;
                plan.fp_consts[ci] = bits;
                plan.fp_nconsts += 1;
            }
            if h >= 8 { return false; }
            own_stk[h] = false;
            h += 1;
            plan.fp_toks[plan.fp_ntoks] = VecFpTok { kind: VFP_CONST, idx: ci as! u8 };
            plan.fp_ntoks += 1;
            p += 1;
            continue;
        }
        if op == 0x20 {
            let loc = ins.a;
            if loc == iv || vec_loc_mutated(code, loop_end, loc) { return false; }
            if (loc as i64) >= nparams + body.locals_len { return false; }
            let vt = if (loc as i64) < nparams { m.val_types[fn_ty.start1 + (loc as i64)] }
                else { m.local_types[body.locals_start + (loc as i64) - nparams] };
            if vt.kind != req_kind { return false; }
            var li: i64 = -1;
            for k in 0..plan.fp_nlocs {
                if plan.fp_locs[k] == loc { li = k; break; }
            }
            if li < 0 {
                if plan.fp_nlocs >= 4 { return false; }
                li = plan.fp_nlocs;
                plan.fp_locs[li] = loc;
                plan.fp_nlocs += 1;
            }
            if h >= 8 { return false; }
            own_stk[h] = false;
            h += 1;
            plan.fp_toks[plan.fp_ntoks] = VecFpTok { kind: VFP_LOCAL, idx: li as! u8 };
            plan.fp_ntoks += 1;
            p += 1;
            continue;
        }
        if op >= add_op && op <= add_op + 3 {
            if h < 2 { return false; }
            let ro = own_stk[h - 1];
            let lo = own_stk[h - 2];
            h -= 2;
            if lo && ro { owned_live -= 1; }
            else if !lo && !ro { owned_live += 1; }
            if owned_live > 2 { return false; }
            own_stk[h] = true;
            h += 1;
            let tk: u8 = if op == add_op { VFP_ADD } else if op == add_op + 1 { VFP_SUB } else if op == add_op + 2 { VFP_MUL } else { VFP_DIV };
            plan.fp_toks[plan.fp_ntoks] = VecFpTok { kind: tk, idx: 0 };
            plan.fp_ntoks += 1;
            p += 1;
            continue;
        }
        return false;
    }
    return h == 1 && plan.nloads >= 1 && plan.fp_nconsts + plan.fp_nlocs <= 4;
}

fn vec_analyze_loop(
    m: const wdec::Module&,
    bi: i64,
    code: const wdec::Instruction[:],
    memory64: bool,
) -> VecLoopPlan {
    var plan = VecLoopPlan {};
    if code.len < 10 || code[0].opcode != 0x03 || (code[0].u64_val as! i64) != -64 { return plan; }

    var depth: i64 = 0;
    var loop_end: i64 = -1;
    var if_count: i64 = 0;
    var store_count: i64 = 0;
    for p in 1..code.len {
        let op = code[p].opcode;
        if op == 0x03 || op == 0x02 || op == 0x1F || op == 0x10 || op == 0x11 || op == 0x0E
            || op == 0x0C || op == 0x0F || op >= 0xFC00 {
            return plan;
        }
        if op >= 0x36 && op <= 0x3E {
            if op != 0x36 && op != 0x37 && op != 0x38 && op != 0x39 && op != 0x3A { return plan; }
            store_count += 1;
            if store_count > 1 { return plan; }
        }
        if op == 0x04 {
            if depth != 0 || if_count != 0 { return plan; }
            if_count += 1;
            depth += 1;
        } else if op == 0x05 {
            return plan;
        } else if op == 0x0B {
            if depth == 0 {
                loop_end = p;
                break;
            }
            depth -= 1;
        } else if op == 0x0D {
            if depth != 0 { return plan; }
        }
    }
    if loop_end < 8 || loop_end > 96 { return plan; }

    // Match counted loop latch at the end of the loop.
    if code[loop_end - 1].opcode != 0x0D || code[loop_end - 1].a != 0 { return plan; }
    let cmp_op = code[loop_end - 2].opcode;
    if cmp_op != 0x49 && cmp_op != 0x54 { return plan; }
    let iv64 = cmp_op == 0x54;
    if iv64 != memory64 { return plan; }
    let add_op: u16 = if iv64 { 0x7C } else { 0x6A };

    let lim_ins = code[loop_end - 3];
    let ok_lc, lc_val = vec_is_const_op(lim_ins, iv64);
    var limit_is_const = false;
    var limit_loc: u32 = 0;
    var limit_const: u64 = 0;
    if ok_lc {
        limit_is_const = true;
        limit_const = lc_val;
    } else if lim_ins.opcode == 0x20 {
        limit_loc = lim_ins.a;
    } else {
        return plan;
    }

    var body_end: i64 = -1;
    var cursor: u32 = 0;
    if loop_end >= 8 && code[loop_end - 4].opcode == 0x22 && code[loop_end - 5].opcode == add_op
        && code[loop_end - 7].opcode == 0x20 && code[loop_end - 7].a == code[loop_end - 4].a {
        let ok1, v1 = vec_is_const_op(code[loop_end - 6], iv64);
        if ok1 && v1 == 1 {
            cursor = code[loop_end - 4].a;
            body_end = loop_end - 7;
        }
    }
    if body_end < 0 && loop_end >= 9 && code[loop_end - 4].opcode == 0x20
        && code[loop_end - 5].opcode == 0x21 && code[loop_end - 4].a == code[loop_end - 5].a
        && code[loop_end - 6].opcode == add_op
        && code[loop_end - 8].opcode == 0x20 && code[loop_end - 8].a == code[loop_end - 4].a {
        let ok1, v1 = vec_is_const_op(code[loop_end - 7], iv64);
        if ok1 && v1 == 1 {
            cursor = code[loop_end - 4].a;
            body_end = loop_end - 8;
        }
    }
    if body_end <= 1 { return plan; }
    if !limit_is_const && (limit_loc == cursor || vec_loc_mutated(code, loop_end, limit_loc)) { return plan; }

    for p in 1..body_end {
        if code[p].opcode == 0x0D { return plan; }
    }

    // A scalar remainder restores temporary locals only if their values can
    // be reconstructed without reading a skipped iteration's definitions.
    for p in 1..body_end {
        if code[p].opcode != 0x21 || (store_count == 0 && p == body_end - 1) { continue; }
        for q in 1..p {
            if code[q].a != code[p].a { continue; }
            if code[q].opcode == 0x21 || code[q].opcode == 0x22 { break; }
            if code[q].opcode == 0x20 { return plan; }
        }
    }

    // Elementwise memory-writing loop: single store right at `body_end - 1`.
    if store_count == 1 {
        let st_ins = code[body_end - 1];
        let st_op = st_ins.opcode;
        if st_ins.b != 0 || st_ins.u64_val > 0x7FFFFFFF { return plan; }
        if st_op != 0x36 && st_op != 0x37 && st_op != 0x38 && st_op != 0x39 && st_op != 0x3A { return plan; }
        let lim_forbid: i32 = if limit_is_const { -1 } else { limit_loc as i32 };
        var binds: VecBind[8] = [VecBind {}; 8];
        var nbinds: i64 = 0;
        var has_guard = false;
        var guard_is_const = false;
        var guard_loc: u32 = 0;
        var guard_const: u64 = 0;
        var pos: i64 = 1;
        vec_consume_prefix(code, pos, body_end - 1, cursor, iv64, -1, lim_forbid,
            binds, nbinds, has_guard, guard_is_const, guard_loc, guard_const);
        if if_count > 0 && !has_guard { return plan; }
        if has_guard && !guard_is_const && vec_loc_mutated(code, loop_end, guard_loc) { return plan; }
        let allow_s0 = st_op == 0x3A;
        let d_raw, ok_d = vec_parse_addr(code, pos, body_end - 1, cursor, iv64, binds, nbinds, allow_s0);
        if !ok_d { return plan; }
        let req_s: u8 = if st_op == 0x3A { 0 } else if st_op == 0x36 || st_op == 0x38 { 2 } else { 3 };
        if d_raw.scale != req_s { return plan; }
        if d_raw.off + st_ins.u64_val > 0x7FFFFFFF { return plan; }
        var dst_addr = d_raw;
        dst_addr.off += st_ins.u64_val;
        if dst_addr.has_base && vec_loc_mutated(code, loop_end, dst_addr.base_loc) { return plan; }

        let val_start = pos;
        let val_end = body_end - 1;
        if val_start >= val_end { return plan; }

        plan.iv64 = iv64;
        plan.cursor = cursor;
        plan.limit_is_const = limit_is_const;
        plan.limit_loc = limit_loc;
        plan.limit_const = limit_const;
        plan.has_guard = has_guard;
        plan.guard_is_const = guard_is_const;
        plan.guard_loc = guard_loc;
        plan.guard_const = guard_const;
        plan.has_binds = nbinds > 0;
        plan.dst_addr = dst_addr;

        if st_op == 0x38 || st_op == 0x39 {
            let is64 = st_op == 0x39;
            if vec_parse_fp_store_expr(m, bi, code, val_start, val_end, loop_end, cursor, iv64, is64, binds, nbinds, plan) {
                plan.kind = if is64 { VEC_F64_MAP_STORE } else { VEC_F32_MAP_STORE };
                return plan;
            }
            return VecLoopPlan {};
        }

        // Integer elementwise map: copy, stream op const/invar, const/invar op stream, or stream0 op stream1.
        let is64_val = st_op == 0x37;
        let ld_op: u16 = if st_op == 0x3A { 0x2D } else if st_op == 0x36 { 0x28 } else { 0x29 };
        let kind_out: u8 = if st_op == 0x3A { VEC_I8_MAP } else if st_op == 0x36 { VEC_I32_MAP_STORE } else { VEC_I64_MAP_STORE };
        var vp = val_start;
        let s0, ok0 = vec_parse_load(code, vp, val_end, cursor, iv64, binds, nbinds, ld_op, allow_s0);
        if ok0 && s0.scale == req_s {
            if s0.has_base && vec_loc_mutated(code, loop_end, s0.base_loc) { return VecLoopPlan {}; }
            if vp == val_end {
                plan.kind = kind_out;
                plan.nloads = 1;
                plan.loads[0] = s0;
                plan.map_op = 0;
                return plan;
            }
            let bop = code[val_end - 1].opcode;
            let bop_ok = if is64_val { bop == 0x7C || bop == 0x7D || bop == 0x83 || bop == 0x84 || bop == 0x85 }
                else if st_op == 0x36 { bop == 0x6A || bop == 0x6B || bop == 0x6C || bop == 0x71 || bop == 0x72 || bop == 0x73 }
                else { bop == 0x6A || bop == 0x6B || bop == 0x71 || bop == 0x72 || bop == 0x73 };
            if bop_ok {
                // Try second load stream: `load(src0); load(src1); bop`
                var vp2 = vp;
                let s1, ok1 = vec_parse_load(code, vp2, val_end - 1, cursor, iv64, binds, nbinds, ld_op, allow_s0);
                if ok1 && s1.scale == req_s && vp2 == val_end - 1 {
                    if s1.has_base && vec_loc_mutated(code, loop_end, s1.base_loc) { return VecLoopPlan {}; }
                    plan.kind = kind_out;
                    plan.nloads = 2;
                    plan.loads[0] = s0;
                    plan.loads[1] = s1;
                    plan.map_op = bop;
                    plan.rhs_is_stream = true;
                    return plan;
                }
                // Try scalar const or invariant local: `load(src0); (const|local); bop`
                if vp + 1 == val_end - 1 {
                    let rk, rv, rl = vec_resolve_invar(code[vp], cursor, is64_val, binds, nbinds);
                    if rk == 1 {
                        plan.kind = kind_out;
                        plan.nloads = 1;
                        plan.loads[0] = s0;
                        plan.map_op = bop;
                        plan.rhs_is_const = true;
                        plan.rhs_const = rv;
                        return plan;
                    }
                    if rk == 2 && !vec_loc_mutated(code, loop_end, rl) {
                        plan.kind = kind_out;
                        plan.nloads = 1;
                        plan.loads[0] = s0;
                        plan.map_op = bop;
                        plan.rhs_loc = rl;
                        return plan;
                    }
                }
            }
        }
        // Try `(const|invar); load(src0); bop`
        if val_start + 2 <= val_end {
            let bop = code[val_end - 1].opcode;
            let bop_ok = if is64_val { bop == 0x7C || bop == 0x7D || bop == 0x83 || bop == 0x84 || bop == 0x85 }
                else if st_op == 0x36 { bop == 0x6A || bop == 0x6B || bop == 0x6C || bop == 0x71 || bop == 0x72 || bop == 0x73 }
                else { bop == 0x6A || bop == 0x6B || bop == 0x71 || bop == 0x72 || bop == 0x73 };
            if bop_ok {
                let rk, rv, rl = vec_resolve_invar(code[val_start], cursor, is64_val, binds, nbinds);
                if rk == 1 || (rk == 2 && !vec_loc_mutated(code, loop_end, rl)) {
                    var vp3 = val_start + 1;
                    let s0b, ok0b = vec_parse_load(code, vp3, val_end - 1, cursor, iv64, binds, nbinds, ld_op, allow_s0);
                    if ok0b && s0b.scale == req_s && vp3 == val_end - 1
                        && (!s0b.has_base || !vec_loc_mutated(code, loop_end, s0b.base_loc)) {
                        plan.kind = kind_out;
                        plan.nloads = 1;
                        plan.loads[0] = s0b;
                        plan.map_op = bop;
                        plan.rhs_is_const = rk == 1;
                        plan.rhs_const = rv;
                        plan.rhs_loc = rl;
                        plan.const_on_lhs = true;
                        return plan;
                    }
                }
            }
        }
        return VecLoopPlan {};
    }

    // Identify `acc` from the final `red_op; local.set $acc` at `body_end - 2 .. body_end`.
    if body_end < 5 || code[body_end - 1].opcode != 0x21 { return plan; }
    let acc = code[body_end - 1].a;
    let red_op = code[body_end - 2].opcode;
    if red_op != 0x7C && red_op != 0x6A && red_op != 0xA0 && red_op != 0x92 { return plan; }
    if acc == cursor || (!limit_is_const && acc == limit_loc) { return plan; }

    let lim_forbid: i32 = if limit_is_const { -1 } else { limit_loc as i32 };
    var binds: VecBind[8] = [VecBind {}; 8];
    var nbinds: i64 = 0;
    var has_guard = false;
    var guard_is_const = false;
    var guard_loc: u32 = 0;
    var guard_const: u64 = 0;

    var pos: i64 = 1;
    vec_consume_prefix(code, pos, body_end - 2, cursor, iv64, acc as i32, lim_forbid,
        binds, nbinds, has_guard, guard_is_const, guard_loc, guard_const);

    // Optional element temp load for f32 map-reduce: `local.set $x (f32.load(addr(i)))`
    var elem_loc: i32 = -1;
    var elem_addr = VecAddr {};
    if red_op == 0x92 {
        var tp = pos;
        let ea, oke = vec_parse_load(code, tp, body_end - 2, cursor, iv64, binds, nbinds, 0x2A);
        if oke && tp < body_end - 2 && code[tp].opcode == 0x21 && code[tp].a != cursor
            && code[tp].a != acc && (limit_is_const || code[tp].a != limit_loc) {
            elem_loc = code[tp].a as i32;
            elem_addr = ea;
            pos = tp + 1;
        }
    }

    // Expect `local.get $acc` here.
    if pos >= body_end - 2 || code[pos].opcode != 0x20 || code[pos].a != acc { return plan; }
    pos += 1;

    // After `local.get $acc`, allow inlined helper param copies & slice bounds guard!
    vec_consume_prefix(code, pos, body_end - 2, cursor, iv64, acc as i32, lim_forbid,
        binds, nbinds, has_guard, guard_is_const, guard_loc, guard_const);

    if if_count > 0 && !has_guard { return plan; }

    let rhs_start = pos;
    let rhs_end = body_end - 2;
    if rhs_start >= rhs_end { return plan; }

    // Verify acc's declared Wasm type matches red_op.
    let fn_ty = m.subtypes[m.functions[bi]];
    let nparams = fn_ty.len1;
    let body = m.bodies[bi];
    if (acc as i64) >= nparams + body.locals_len { return plan; }
    let acc_vt = if (acc as i64) < nparams { m.val_types[fn_ty.start1 + (acc as i64)] }
        else { m.local_types[body.locals_start + (acc as i64) - nparams] };

    plan.iv64 = iv64;
    plan.cursor = cursor;
    plan.limit_is_const = limit_is_const;
    plan.limit_loc = limit_loc;
    plan.limit_const = limit_const;
    plan.has_guard = has_guard;
    plan.guard_is_const = guard_is_const;
    plan.guard_loc = guard_loc;
    plan.guard_const = guard_const;
    plan.acc = acc;
    plan.elem_loc = elem_loc;
    plan.has_binds = nbinds > 0;

    if red_op == 0x7C && acc_vt.kind == wtype::ValKind.I64 && elem_loc < 0 {
        var rp = rhs_start;
        var nl: i64 = 0;
        var lds: VecAddr[4] = [VecAddr {}, VecAddr {}, VecAddr {}, VecAddr {}];
        if vec_parse_i64_load_sum(code, rp, rhs_end, cursor, iv64, binds, nbinds, lds, nl) && rp == rhs_end {
            for k in 0..nl {
                if lds[k].has_base && (lds[k].base_loc == acc || lds[k].base_loc == cursor) { return plan; }
            }
            plan.kind = VEC_I64_SUM;
            plan.nloads = nl;
            plan.loads = lds;
            return plan;
        }
    } else if red_op == 0x6A && acc_vt.kind == wtype::ValKind.I32 && elem_loc < 0 {
        var rp = rhs_start;
        let a0, ok0 = vec_parse_load(code, rp, rhs_end, cursor, iv64, binds, nbinds, 0x28);
        if ok0 && a0.scale == 2 {
            if rp == rhs_end {
                if a0.has_base && (a0.base_loc == acc || a0.base_loc == cursor) { return plan; }
                plan.kind = VEC_I32_SUM;
                plan.nloads = 1;
                plan.loads[0] = a0;
                return plan;
            }
            let a1, ok1 = vec_parse_load(code, rp, rhs_end, cursor, iv64, binds, nbinds, 0x28);
            if ok1 && a1.scale == 2 && rp + 1 == rhs_end && code[rp].opcode == 0x6C {
                if (a0.has_base && (a0.base_loc == acc || a0.base_loc == cursor))
                    || (a1.has_base && (a1.base_loc == acc || a1.base_loc == cursor)) {
                    return plan;
                }
                plan.kind = VEC_I32_DOT;
                plan.nloads = 2;
                plan.loads[0] = a0;
                plan.loads[1] = a1;
                return plan;
            }
        }
    } else if red_op == 0xA0 && acc_vt.kind == wtype::ValKind.F64 && elem_loc < 0 {
        var rp = rhs_start;
        let a0, ok0 = vec_parse_load(code, rp, rhs_end, cursor, iv64, binds, nbinds, 0x2B);
        if ok0 && a0.scale == 3 {
            if rp == rhs_end {
                if a0.has_base && (a0.base_loc == acc || a0.base_loc == cursor) { return plan; }
                plan.kind = VEC_F64_SUM;
                plan.nloads = 1;
                plan.loads[0] = a0;
                return plan;
            }
            let a1, ok1 = vec_parse_load(code, rp, rhs_end, cursor, iv64, binds, nbinds, 0x2B);
            if ok1 && a1.scale == 3 && rp + 1 == rhs_end && code[rp].opcode == 0xA2 {
                if (a0.has_base && (a0.base_loc == acc || a0.base_loc == cursor))
                    || (a1.has_base && (a1.base_loc == acc || a1.base_loc == cursor)) {
                    return plan;
                }
                plan.kind = VEC_F64_DOT;
                plan.nloads = 2;
                plan.loads[0] = a0;
                plan.loads[1] = a1;
                return plan;
            }
        }
    } else if red_op == 0x92 && acc_vt.kind == wtype::ValKind.F32 && elem_loc >= 0 && elem_addr.scale == 2 {
        if vec_check_f32_expr(code, rhs_start, rhs_end, elem_loc as u32) {
            if elem_addr.has_base && (elem_addr.base_loc == acc || elem_addr.base_loc == cursor) { return plan; }
            plan.kind = VEC_F32_MAP;
            plan.nloads = 1;
            plan.loads[0] = elem_addr;
            plan.expr_start = rhs_start;
            plan.expr_end = rhs_end;
            return plan;
        }
    }
    return plan;
}

// Compute host pointer `dst = R12 + base + (cursor << scale) + off` (preserves RAX=cursor, RCX=end_idx).
fn vec_emit_ptr_init(
    a: X64Asm&,
    vs: const X64VState&,
    offsets: const i32[:],
    addr: VecAddr,
    iv64: bool,
    dst: u8,
    rdi_off: i32 = -1,
    r11_off: i32 = -1,
) {
    x64_mov_rr(a, true, dst, RAX);
    if addr.scale > 0 { x64_shift_imm(a, true, 4, dst, addr.scale); }
    if addr.has_base {
        vec_load_gp(a, vs, offsets, iv64, R11, addr.base_loc, rdi_off, r11_off);
        x64_add_rr(a, true, dst, R11);
    }
    if addr.off > 0 {
        x64_add_ri(a, true, dst, addr.off as! i32);
    }
    x64_add_rr(a, true, dst, R12);
}

// Exact pre-loop memory bounds check for an affine stream up to `end_idx` (in end_reg):
//   base + ((end_idx - 1) << scale) + off + width <= mem0_len  (with wrap & carry protection).
fn vec_emit_stream_check_safe(
    a: X64Asm&,
    vs: const X64VState&,
    offsets: const i32[:],
    addr: VecAddr,
    iv64: bool,
    width: u64,
    end_reg: u8,
    tmp: u8,
    scalar_lbl: i64,
    rdi_off: i32 = -1,
    r11_off: i32 = -1,
) {
    x64_mov_rr(a, true, R11, end_reg);
    if !iv64 {
        let max_lim = (0x7FFFFFFF >> (addr.scale as u64)) as i32;
        x64_cmp_ri(a, true, R11, max_lim);
        x64_jcc(a, CC_A, scalar_lbl);
    } else {
        x64_shift_imm(a, true, 5, R11, (61 - (addr.scale as i64)) as! u8);
        x64_test_rr(a, true, R11, R11);
        x64_jcc(a, CC_NE, scalar_lbl);
        x64_mov_rr(a, true, R11, end_reg);
    }
    x64_sub_ri(a, true, R11, 1);
    if addr.scale > 0 { x64_shift_imm(a, true, 4, R11, addr.scale); }
    if addr.has_base {
        vec_load_gp(a, vs, offsets, iv64, tmp, addr.base_loc, rdi_off, r11_off);
        x64_add_rr(a, true, R11, tmp);
        x64_jcc(a, CC_B, scalar_lbl);
        if !iv64 {
            x64_mov_rr(a, true, tmp, R11);
            x64_shift_imm(a, true, 5, tmp, 32);
            x64_test_rr(a, true, tmp, tmp);
            x64_jcc(a, CC_NE, scalar_lbl);
        }
    }
    let tail_add = addr.off + width;
    if tail_add > 0 {
        x64_add_ri(a, true, R11, tail_add as! i32);
        x64_jcc(a, CC_B, scalar_lbl);
    }
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, R11, R15, a.mem0_len_slot); }
    else { x64_cmp_rr(a, true, R11, R13); }
    x64_jcc(a, CC_A, scalar_lbl);
}

// Exact pre-loop alias check for memory-writing elementwise loops:
// Safe iff `src_reg == dst_reg` (exact in-place) OR `[dst, dst+bytes)` disjoint from `[src, src+bytes)`.
// Otherwise branches to `scalar_lbl`. Uses only `tmp` as scratch.
fn vec_emit_alias_check(
    a: X64Asm&,
    dst_reg: u8,
    src_reg: u8,
    scale: u8,
    tmp: u8,
    scalar_lbl: i64,
) {
    let ok_lbl = x64_new_label(a);
    x64_cmp_rr(a, true, src_reg, dst_reg);
    x64_jcc(a, CC_E, ok_lbl);
    x64_mov_rr(a, true, tmp, RCX);
    x64_sub_rr(a, true, tmp, RAX);
    if scale > 0 { x64_shift_imm(a, true, 4, tmp, scale); }
    x64_add_rr(a, true, tmp, dst_reg);
    x64_cmp_rr(a, true, tmp, src_reg);
    x64_jcc(a, CC_BE, ok_lbl);
    x64_mov_rr(a, true, tmp, RCX);
    x64_sub_rr(a, true, tmp, RAX);
    if scale > 0 { x64_shift_imm(a, true, 4, tmp, scale); }
    x64_add_rr(a, true, tmp, src_reg);
    x64_cmp_rr(a, true, tmp, dst_reg);
    x64_jcc(a, CC_A, scalar_lbl);
    x64_bind(a, ok_lbl);
}

fn vec_pick_free_xmms(vs: const X64VState&, out: u8[8]&) -> i64 {
    let used = vs.xmm_pinned_mask | vs.flocal_pinned_mask;
    var n: i64 = 0;
    for r in 0..16 {
        if r == 0 || r == 1 || r == 2 || r == 3 || r >= 10 {
            if (used & vs_reg_bit(r as! u8)) == 0 {
                out[n] = r as! u8;
                n += 1;
                if n == 8 { break; }
            }
        }
    }
    return n;
}

fn x64_vec_loop(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    m: const wdec::Module&,
    bi: i64,
    code: const wdec::Instruction[:],
    memory64: bool,
    loop_end_lbl: i64 = -1,
) {
    if a.isa < 3 || m.memories.len == 0 { return; }
    let plan = vec_analyze_loop(m, bi, code, memory64);
    if plan.kind == VEC_NONE { return; }

    var i64_mode: u8 = 0;
    var i64_base = VecAddr {};
    if plan.kind == VEC_I64_SUM {
        if plan.nloads == 1 && plan.loads[0].scale == 3 {
            i64_mode = 1;
            i64_base = plan.loads[0];
        } else if plan.nloads == 2 && plan.loads[0].scale == 4 && plan.loads[1].scale == 4
            && plan.loads[0].has_base == plan.loads[1].has_base
            && (!plan.loads[0].has_base || plan.loads[0].base_loc == plan.loads[1].base_loc) {
            let min_o = if plan.loads[0].off < plan.loads[1].off { plan.loads[0].off } else { plan.loads[1].off };
            let max_o = if plan.loads[0].off > plan.loads[1].off { plan.loads[0].off } else { plan.loads[1].off };
            if max_o == min_o + 8 {
                i64_mode = 2;
                i64_base = VecAddr { has_base: plan.loads[0].has_base, base_loc: plan.loads[0].base_loc, scale: 4, off: min_o };
            }
        } else if plan.nloads == 4 && plan.loads[0].scale == 5 {
            var same = true;
            var min_o = plan.loads[0].off;
            for k in 1..4 {
                if plan.loads[k].scale != 5 || plan.loads[k].has_base != plan.loads[0].has_base
                    || (plan.loads[0].has_base && plan.loads[k].base_loc != plan.loads[0].base_loc) {
                    same = false; break;
                }
                if plan.loads[k].off < min_o { min_o = plan.loads[k].off; }
            }
            if same {
                var mask: u32 = 0;
                for k in 0..4 {
                    let diff = plan.loads[k].off - min_o;
                    if diff == 0 { mask |= 1; }
                    else if diff == 8 { mask |= 2; }
                    else if diff == 16 { mask |= 4; }
                    else if diff == 24 { mask |= 8; }
                }
                if mask == 15 {
                    i64_mode = 3;
                    i64_base = VecAddr { has_base: plan.loads[0].has_base, base_loc: plan.loads[0].base_loc, scale: 5, off: min_o };
                }
            }
        }
        if i64_mode == 0 { return; }
    }

    var free_x: u8[8] = [0; 8];
    let nfree = vec_pick_free_xmms(vs, free_x);
    if nfree < 4 { return; }
    let unroll4_i8 = plan.kind == VEC_I8_MAP && nfree >= 5;
    let step: i64 = if plan.kind == VEC_I64_SUM {
        if i64_mode == 1 { 16 } else if i64_mode == 2 { 8 } else { 4 }
    } else if plan.kind == VEC_I32_SUM || plan.kind == VEC_I32_DOT || plan.kind == VEC_I32_MAP_STORE || plan.kind == VEC_F32_MAP_STORE {
        16
    } else if plan.kind == VEC_I8_MAP {
        if unroll4_i8 { 128 } else { 64 }
    } else if plan.kind == VEC_I64_MAP_STORE || plan.kind == VEC_F64_MAP_STORE {
        8
    } else if plan.kind == VEC_F64_SUM || plan.kind == VEC_F64_DOT {
        4
    } else {
        8
    };
    if (plan.kind == VEC_F32_MAP_STORE || plan.kind == VEC_F64_MAP_STORE)
        && nfree < 4 + plan.fp_nconsts + plan.fp_nlocs {
        return;
    }

    var const_bits: u32[4] = [0; 4];
    var const_regs: u8[4] = [0; 4];
    var nconsts: i64 = 0;
    if plan.kind == VEC_F32_MAP {
        for p in plan.expr_start..plan.expr_end {
            if code[p].opcode == 0x43 {
                let bits = code[p].a;
                var found = false;
                for c in 0..nconsts {
                    if const_bits[c] == bits { found = true; break; }
                }
                if !found {
                    if nconsts >= 4 || nfree < 4 + nconsts + 1 { return; }
                    const_bits[nconsts] = bits;
                    const_regs[nconsts] = free_x[4 + nconsts];
                    nconsts += 1;
                }
            }
        }
    }

    let scalar_lbl = x64_new_label(a);
    let more_lbl = x64_new_label(a);
    let save_rdi = (vs.pinned_mask & vs_reg_bit(RDI)) != 0;
    let save_r11 = (vs.pinned_mask & vs_reg_bit(R11)) != 0;
    if save_rdi { x64_push(a, RDI); }
    if save_r11 { x64_push(a, R11); }
    let rdi_off: i32 = if save_rdi { if save_r11 { 8 } else { 0 } } else { -1 };
    let r11_off: i32 = if save_r11 { 0 } else { -1 };

    // 1. Load cursor -> RAX, limit -> RCX (zero-extended to 64 bits if !iv64).
    vec_load_gp(a, vs, offsets, plan.iv64, RAX, plan.cursor, rdi_off, r11_off);
    if plan.limit_is_const {
        x64_mov_ri_opt(a, plan.iv64, RCX, plan.limit_const);
    } else {
        vec_load_gp(a, vs, offsets, plan.iv64, RCX, plan.limit_loc, rdi_off, r11_off);
    }

    // 2. If slice guard present, require limit <= guard_bound (unsigned).
    if plan.has_guard {
        if plan.guard_is_const {
            x64_mov_ri_opt(a, plan.iv64, R11, plan.guard_const);
        } else {
            vec_load_gp(a, vs, offsets, plan.iv64, R11, plan.guard_loc, rdi_off, r11_off);
        }
        x64_cmp_rr(a, true, RCX, R11);
        x64_jcc(a, CC_A, scalar_lbl);
    }

    // 3. Require cursor < limit. If no temp locals need final scalar values and loop_end_lbl >= 0,
    // allow exact full-chunk exit straight to loop_end_lbl (0 trailing scalar iterations!).
    let allow_exact_exit = loop_end_lbl >= 0 && !plan.has_binds && plan.elem_loc < 0;
    x64_cmp_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_AE, scalar_lbl);
    x64_mov_rr(a, true, R11, RCX);
    x64_sub_rr(a, true, R11, RAX);
    if !allow_exact_exit { x64_sub_ri(a, true, R11, 1); }
    x64_alu_ri(a, true, 4, R11, -(step as i32));
    x64_test_rr(a, true, R11, R11);
    x64_jcc(a, CC_E, scalar_lbl);
    x64_lea_sib_w(a, true, RCX, RAX, R11);

    // 4. Exact pre-loop memory bounds check for all streams up to `end_idx` (RCX).
    if plan.kind == VEC_I64_SUM {
        let w: u64 = if i64_mode == 1 { 8 } else if i64_mode == 2 { 16 } else { 32 };
        vec_emit_stream_check_safe(a, vs, offsets, i64_base, plan.iv64, w, RCX, RDI, scalar_lbl, rdi_off, r11_off);
    } else if plan.kind == VEC_I32_SUM {
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[0], plan.iv64, 4, RCX, RDI, scalar_lbl, rdi_off, r11_off);
    } else if plan.kind == VEC_I32_DOT {
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[0], plan.iv64, 4, RCX, RDI, scalar_lbl, rdi_off, r11_off);
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[1], plan.iv64, 4, RCX, RDI, scalar_lbl, rdi_off, r11_off);
    } else if plan.kind == VEC_F64_SUM {
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[0], plan.iv64, 8, RCX, RDI, scalar_lbl, rdi_off, r11_off);
    } else if plan.kind == VEC_F64_DOT {
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[0], plan.iv64, 8, RCX, RDI, scalar_lbl, rdi_off, r11_off);
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[1], plan.iv64, 8, RCX, RDI, scalar_lbl, rdi_off, r11_off);
    } else if plan.kind == VEC_F32_MAP {
        vec_emit_stream_check_safe(a, vs, offsets, plan.loads[0], plan.iv64, 4, RCX, RDI, scalar_lbl, rdi_off, r11_off);
    } else if plan.kind >= VEC_I8_MAP && plan.kind <= VEC_F64_MAP_STORE {
        let ew: u64 = if plan.kind == VEC_I8_MAP { 1 }
            else if plan.kind == VEC_I32_MAP_STORE || plan.kind == VEC_F32_MAP_STORE { 4 }
            else { 8 };
        vec_emit_stream_check_safe(a, vs, offsets, plan.dst_addr, plan.iv64, ew, RCX, RDI, scalar_lbl, rdi_off, r11_off);
        for k in 0..plan.nloads {
            if !vec_addr_eq(plan.loads[k], plan.dst_addr) {
                vec_emit_stream_check_safe(a, vs, offsets, plan.loads[k], plan.iv64, ew, RCX, RDI, scalar_lbl, rdi_off, r11_off);
            }
        }
    }

    // 5. Emit vectorized loop body.
    if plan.kind == VEC_I64_SUM {
        vec_emit_ptr_init(a, vs, offsets, i64_base, plan.iv64, RDI, rdi_off, r11_off);
        vec_vpxor_zero(a, 0);
        vec_vpxor_zero(a, 1);
        vec_vpxor_zero(a, 2);
        vec_vpxor_zero(a, 3);
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        vec_vpaddq_rm(a, 0, 0, RDI, 0);
        vec_vpaddq_rm(a, 1, 1, RDI, 32);
        vec_vpaddq_rm(a, 2, 2, RDI, 64);
        vec_vpaddq_rm(a, 3, 3, RDI, 96);
        x64_add_ri(a, true, RDI, 128);
        x64_add_ri(a, true, RAX, step as! i32);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vpaddq_rr(a, 0, 0, 1);
        vec_vpaddq_rr(a, 2, 2, 3);
        vec_vpaddq_rr(a, 0, 0, 2);
        vec_vextracti128_hi(a, 1, 0);
        vec_vpaddq_xmm(a, 0, 0, 1);
        vec_vpshufd(a, 1, 0, 0x4E);
        vec_vpaddq_xmm(a, 0, 0, 1);
        x64_movq_gpr_xmm(a, R11, 0);
        vec_vzeroupper(a);
        vec_load_gp(a, vs, offsets, true, RDI, plan.acc, rdi_off, r11_off);
        x64_add_rr(a, true, RDI, R11);
        vec_store_gp(a, vs, offsets, true, plan.acc, RDI, rdi_off, r11_off);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    } else if plan.kind == VEC_I32_SUM {
        vec_emit_ptr_init(a, vs, offsets, plan.loads[0], plan.iv64, RDI, rdi_off, r11_off);
        vec_vpxor_zero(a, 0);
        vec_vpxor_zero(a, 1);
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        vec_vpaddd_rm(a, 0, 0, RDI, 0);
        vec_vpaddd_rm(a, 1, 1, RDI, 32);
        x64_add_ri(a, true, RDI, 64);
        x64_add_ri(a, true, RAX, 16);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vpaddd_rr(a, 0, 0, 1);
        vec_vextracti128_hi(a, 1, 0);
        vec_vpaddd_xmm(a, 0, 0, 1);
        vec_vpshufd(a, 1, 0, 0x4E);
        vec_vpaddd_xmm(a, 0, 0, 1);
        vec_vpshufd(a, 1, 0, 0xB1);
        vec_vpaddd_xmm(a, 0, 0, 1);
        x64_movd_gpr_xmm(a, R11, 0);
        vec_vzeroupper(a);
        vec_load_gp(a, vs, offsets, false, RDI, plan.acc, rdi_off, r11_off);
        x64_add_rr(a, false, RDI, R11);
        vec_store_gp(a, vs, offsets, false, plan.acc, RDI, rdi_off, r11_off);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    } else if plan.kind == VEC_I32_DOT {
        vec_emit_ptr_init(a, vs, offsets, plan.loads[0], plan.iv64, RDI, rdi_off, r11_off);
        vec_emit_ptr_init(a, vs, offsets, plan.loads[1], plan.iv64, RDX, rdi_off, r11_off);
        vec_vpxor_zero(a, 0);
        vec_vpxor_zero(a, 1);
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        vec_vmovdqu_ld(a, 2, RDI, 0);
        vec_vpmulld_rm(a, 2, 2, RDX, 0);
        vec_vpaddd_rr(a, 0, 0, 2);
        vec_vmovdqu_ld(a, 3, RDI, 32);
        vec_vpmulld_rm(a, 3, 3, RDX, 32);
        vec_vpaddd_rr(a, 1, 1, 3);
        x64_add_ri(a, true, RDI, 64);
        x64_add_ri(a, true, RDX, 64);
        x64_add_ri(a, true, RAX, 16);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vpaddd_rr(a, 0, 0, 1);
        vec_vextracti128_hi(a, 1, 0);
        vec_vpaddd_xmm(a, 0, 0, 1);
        vec_vpshufd(a, 1, 0, 0x4E);
        vec_vpaddd_xmm(a, 0, 0, 1);
        vec_vpshufd(a, 1, 0, 0xB1);
        vec_vpaddd_xmm(a, 0, 0, 1);
        x64_movd_gpr_xmm(a, R11, 0);
        vec_vzeroupper(a);
        vec_load_gp(a, vs, offsets, false, RDI, plan.acc, rdi_off, r11_off);
        x64_add_rr(a, false, RDI, R11);
        vec_store_gp(a, vs, offsets, false, plan.acc, RDI, rdi_off, r11_off);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    } else if plan.kind == VEC_F64_SUM || plan.kind == VEC_F64_DOT {
        vec_emit_ptr_init(a, vs, offsets, plan.loads[0], plan.iv64, RDI, rdi_off, r11_off);
        if plan.kind == VEC_F64_DOT {
            vec_emit_ptr_init(a, vs, offsets, plan.loads[1], plan.iv64, RDX, rdi_off, r11_off);
        }
        vec_load_fp(a, vs, offsets, true, 0, plan.acc, rdi_off, r11_off);
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        vec_vmovupd_ld(a, 1, RDI, 0);
        if plan.kind == VEC_F64_DOT {
            vec_vmulpd_rm(a, 1, 1, RDX, 0);
            x64_add_ri(a, true, RDX, 32);
        }
        vec_vaddsd_rr(a, 0, 0, 1);
        vec_vunpckhpd_rr(a, 2, 1, 1);
        vec_vaddsd_rr(a, 0, 0, 2);
        vec_vextractf128_hi(a, 3, 1);
        vec_vaddsd_rr(a, 0, 0, 3);
        vec_vunpckhpd_rr(a, 2, 3, 3);
        vec_vaddsd_rr(a, 0, 0, 2);
        x64_add_ri(a, true, RDI, 32);
        x64_add_ri(a, true, RAX, 4);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vzeroupper(a);
        vec_store_fp(a, vs, offsets, true, plan.acc, 0, rdi_off, r11_off);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    } else if plan.kind == VEC_F32_MAP {
        vec_emit_ptr_init(a, vs, offsets, plan.loads[0], plan.iv64, RDI, rdi_off, r11_off);
        for c in 0..nconsts {
            let ro = x64_add_u32_rodata(a, const_bits[c]);
            vec_vbroadcastss_rip(a, const_regs[c], ro);
        }
        vec_load_fp(a, vs, offsets, false, 0, plan.acc, rdi_off, r11_off);
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        vec_vmovups_ld(a, 1, RDI, 0);
        var stk: u8[8] = [0; 8];
        var stk_own: bool[8] = [false; 8];
        var sp: i64 = 0;
        var tmp_used: u32 = 0;
        for p in plan.expr_start..plan.expr_end {
            let ins = code[p];
            let op = ins.opcode;
            if op == 0x20 {
                stk[sp] = 1;
                stk_own[sp] = false;
                sp += 1;
            } else if op == 0x43 {
                var cr: u8 = 0;
                for c in 0..nconsts {
                    if const_bits[c] == ins.a { cr = const_regs[c]; break; }
                }
                stk[sp] = cr;
                stk_own[sp] = false;
                sp += 1;
            } else {
                sp -= 1;
                let rhs = stk[sp];
                let rhs_own = stk_own[sp];
                sp -= 1;
                let lhs = stk[sp];
                let lhs_own = stk_own[sp];
                var dst: u8 = 2;
                if lhs_own {
                    dst = lhs;
                    if rhs_own { tmp_used &= ~(1 << ((rhs - 2) as u32)); }
                } else if rhs_own {
                    dst = rhs;
                } else {
                    if (tmp_used & 1) == 0 { dst = 2; tmp_used |= 1; }
                    else { dst = 3; tmp_used |= 2; }
                }
                if op == 0x92 { vec_vaddps_rr(a, dst, lhs, rhs); }
                else if op == 0x93 { vec_vsubps_rr(a, dst, lhs, rhs); }
                else if op == 0x94 { vec_vmulps_rr(a, dst, lhs, rhs); }
                else { vec_vdivps_rr(a, dst, lhs, rhs); }
                stk[sp] = dst;
                stk_own[sp] = true;
                sp += 1;
            }
        }
        let res_y = stk[0];
        let scratch_x: u8 = if res_y == 2 { 3 } else { 2 };
        vec_vaddss_rr(a, 0, 0, res_y);
        vec_vpshufd(a, scratch_x, res_y, 0x01);
        vec_vaddss_rr(a, 0, 0, scratch_x);
        vec_vpshufd(a, scratch_x, res_y, 0x02);
        vec_vaddss_rr(a, 0, 0, scratch_x);
        vec_vpshufd(a, scratch_x, res_y, 0x03);
        vec_vaddss_rr(a, 0, 0, scratch_x);
        vec_vextractf128_hi(a, 1, res_y);
        vec_vaddss_rr(a, 0, 0, 1);
        vec_vpshufd(a, scratch_x, 1, 0x01);
        vec_vaddss_rr(a, 0, 0, scratch_x);
        vec_vpshufd(a, scratch_x, 1, 0x02);
        vec_vaddss_rr(a, 0, 0, scratch_x);
        vec_vpshufd(a, scratch_x, 1, 0x03);
        vec_vaddss_rr(a, 0, 0, scratch_x);
        x64_add_ri(a, true, RDI, 32);
        x64_add_ri(a, true, RAX, 8);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vzeroupper(a);
        vec_store_fp(a, vs, offsets, false, plan.acc, 0, rdi_off, r11_off);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    } else if plan.kind == VEC_I8_MAP || plan.kind == VEC_I32_MAP_STORE || plan.kind == VEC_I64_MAP_STORE {
        let eb: i64 = if plan.kind == VEC_I8_MAP { 1 } else if plan.kind == VEC_I32_MAP_STORE { 4 } else { 8 };
        let sc = plan.dst_addr.scale;
        let s0_same = vec_addr_eq(plan.loads[0], plan.dst_addr);
        let s1_same = plan.rhs_is_stream && vec_addr_eq(plan.loads[1], plan.dst_addr);
        let s1_eq_s0 = plan.rhs_is_stream && vec_addr_eq(plan.loads[1], plan.loads[0]);
        vec_emit_ptr_init(a, vs, offsets, plan.dst_addr, plan.iv64, RDI, rdi_off, r11_off);
        var src0_r: u8 = RDI;
        var src1_r: u8 = RDI;
        if !s0_same {
            vec_emit_ptr_init(a, vs, offsets, plan.loads[0], plan.iv64, RDX, rdi_off, r11_off);
            vec_emit_alias_check(a, RDI, RDX, sc, R11, scalar_lbl);
            src0_r = RDX;
        }
        if plan.rhs_is_stream {
            if s1_same {
                src1_r = RDI;
            } else if s1_eq_s0 {
                src1_r = src0_r;
            } else if src0_r == RDI {
                vec_emit_ptr_init(a, vs, offsets, plan.loads[1], plan.iv64, RDX, rdi_off, r11_off);
                vec_emit_alias_check(a, RDI, RDX, sc, R11, scalar_lbl);
                src1_r = RDX;
            } else {
                let pop_fail = x64_new_label(a);
                let ok_s1 = x64_new_label(a);
                x64_push(a, RDX);
                let ro_a: i32 = if rdi_off >= 0 { rdi_off + 8 } else { -1 };
                let r11_a: i32 = if r11_off >= 0 { r11_off + 8 } else { -1 };
                vec_emit_ptr_init(a, vs, offsets, plan.loads[1], plan.iv64, RDX, ro_a, r11_a);
                vec_emit_alias_check(a, RDI, RDX, sc, R11, pop_fail);
                x64_mov_rr(a, true, R11, RDX);
                x64_pop(a, RDX);
                x64_jmp(a, ok_s1);
                x64_bind(a, pop_fail);
                x64_pop(a, RDX);
                x64_jmp(a, scalar_lbl);
                x64_bind(a, ok_s1);
                src1_r = R11;
            }
        }
        // Broadcast invariant scalar operand into const_y (YMM10 if 4x-unrolled i8, else YMM2).
        let const_y: u8 = if unroll4_i8 { free_x[4] } else { 2 };
        if plan.map_op != 0 && !plan.rhs_is_stream {
            if plan.rhs_is_const {
                x64_mov_ri_opt(a, eb == 8, R11, plan.rhs_const);
            } else {
                vec_load_gp(a, vs, offsets, eb == 8, R11, plan.rhs_loc, rdi_off, r11_off);
            }
            if eb == 8 { x64_movq_xmm_gpr(a, const_y, R11); vec_vpbroadcastq(a, const_y, const_y); }
            else if eb == 4 { x64_movd_xmm_gpr(a, const_y, R11); vec_vpbroadcastd(a, const_y, const_y); }
            else { x64_movd_xmm_gpr(a, const_y, R11); vec_vpbroadcastb(a, const_y, const_y); }
        }
        let n_unr: i64 = if unroll4_i8 { 4 } else { 2 };
        let byte_adv: i32 = (n_unr * 32) as! i32;
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        for u in 0..n_unr {
            let yd = u as! u8;
            let dp = (u * 32) as! i32;
            vec_vmovdqu_ld(a, yd, src0_r, dp);
            if plan.map_op != 0 {
                if plan.rhs_is_stream {
                    vec_emit_int_ymm_rm(a, eb, plan.map_op, yd, yd, src1_r, dp);
                } else if plan.const_on_lhs && (plan.map_op == 0x6B || plan.map_op == 0x7D) {
                    vec_emit_int_ymm_rrr(a, eb, plan.map_op, yd, const_y, yd);
                } else {
                    vec_emit_int_ymm_rrr(a, eb, plan.map_op, yd, yd, const_y);
                }
            }
            vec_vmovdqu_st(a, RDI, dp, yd);
        }
        x64_add_ri(a, true, RDI, byte_adv);
        if src0_r != RDI { x64_add_ri(a, true, src0_r, byte_adv); }
        if plan.rhs_is_stream && src1_r != RDI && src1_r != src0_r { x64_add_ri(a, true, src1_r, byte_adv); }
        x64_add_ri(a, true, RAX, step as! i32);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vzeroupper(a);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    } else if plan.kind == VEC_F32_MAP_STORE || plan.kind == VEC_F64_MAP_STORE {
        let is64 = plan.kind == VEC_F64_MAP_STORE;
        let sc = plan.dst_addr.scale;
        let s0_same = vec_addr_eq(plan.loads[0], plan.dst_addr);
        let s1_same = plan.nloads == 2 && vec_addr_eq(plan.loads[1], plan.dst_addr);
        vec_emit_ptr_init(a, vs, offsets, plan.dst_addr, plan.iv64, RDI, rdi_off, r11_off);
        var src0_r: u8 = RDI;
        var src1_r: u8 = RDI;
        var have_r11_ptr = false;
        if !s0_same {
            vec_emit_ptr_init(a, vs, offsets, plan.loads[0], plan.iv64, RDX, rdi_off, r11_off);
            vec_emit_alias_check(a, RDI, RDX, sc, R11, scalar_lbl);
            src0_r = RDX;
        }
        if plan.nloads == 2 && !s1_same {
            if src0_r == RDI {
                vec_emit_ptr_init(a, vs, offsets, plan.loads[1], plan.iv64, RDX, rdi_off, r11_off);
                vec_emit_alias_check(a, RDI, RDX, sc, R11, scalar_lbl);
                src1_r = RDX;
            } else {
                // Both src0 (RDX) and src1 (R11) differ from dst (RDI).
                // Save RDX briefly on stack while initializing + alias-checking src1 in RDX, then move to R11.
                let pop_fail = x64_new_label(a);
                let ok_s1 = x64_new_label(a);
                x64_push(a, RDX);
                let ro_a: i32 = if rdi_off >= 0 { rdi_off + 8 } else { -1 };
                let r11_a: i32 = if r11_off >= 0 { r11_off + 8 } else { -1 };
                vec_emit_ptr_init(a, vs, offsets, plan.loads[1], plan.iv64, RDX, ro_a, r11_a);
                vec_emit_alias_check(a, RDI, RDX, sc, R11, pop_fail);
                x64_mov_rr(a, true, R11, RDX);
                x64_pop(a, RDX);
                x64_jmp(a, ok_s1);
                x64_bind(a, pop_fail);
                x64_pop(a, RDX);
                x64_jmp(a, scalar_lbl);
                x64_bind(a, ok_s1);
                src1_r = R11;
                have_r11_ptr = true;
            }
        }
        // Broadcast constants and invariant FP locals into free_x[4..].
        var c_regs: u8[4] = [0; 4];
        var l_regs: u8[4] = [0; 4];
        var fx_i: i64 = 4;
        for c in 0..plan.fp_nconsts {
            c_regs[c] = free_x[fx_i];
            fx_i += 1;
            if is64 {
                let ro = x64_add_u64_rodata(a, plan.fp_consts[c]);
                vec_vbroadcastsd_rip(a, c_regs[c], ro);
            } else {
                let ro = x64_add_u32_rodata(a, plan.fp_consts[c] as! u32);
                vec_vbroadcastss_rip(a, c_regs[c], ro);
            }
        }
        for l in 0..plan.fp_nlocs {
            l_regs[l] = free_x[fx_i];
            fx_i += 1;
            vec_load_fp(a, vs, offsets, is64, l_regs[l], plan.fp_locs[l], rdi_off, r11_off);
            if is64 { vec_vbroadcastsd_reg(a, l_regs[l], l_regs[l]); }
            else { vec_vbroadcastss_reg(a, l_regs[l], l_regs[l]); }
        }
        let _ = have_r11_ptr;
        if !a.small { x64_align16(a); }
        x64_bind(a, more_lbl);
        for unroll in 0..2 {
            let disp: i32 = (unroll * 32) as! i32;
            if is64 { vec_vmovupd_ld(a, 0, src0_r, disp); }
            else { vec_vmovups_ld(a, 0, src0_r, disp); }
            if plan.nloads == 2 {
                if is64 { vec_vmovupd_ld(a, 1, src1_r, disp); }
                else { vec_vmovups_ld(a, 1, src1_r, disp); }
            }
            var stk: u8[8] = [0; 8];
            var stk_own: bool[8] = [false; 8];
            var sp: i64 = 0;
            var tmp_used: u32 = 0;
            for ti in 0..plan.fp_ntoks {
                let tk = plan.fp_toks[ti];
                if tk.kind == VFP_LOAD0 {
                    stk[sp] = 0; stk_own[sp] = false; sp += 1;
                } else if tk.kind == VFP_LOAD1 {
                    stk[sp] = 1; stk_own[sp] = false; sp += 1;
                } else if tk.kind == VFP_CONST {
                    stk[sp] = c_regs[tk.idx]; stk_own[sp] = false; sp += 1;
                } else if tk.kind == VFP_LOCAL {
                    stk[sp] = l_regs[tk.idx]; stk_own[sp] = false; sp += 1;
                } else {
                    sp -= 1;
                    let rhs = stk[sp];
                    let rhs_own = stk_own[sp];
                    sp -= 1;
                    let lhs = stk[sp];
                    let lhs_own = stk_own[sp];
                    var dst: u8 = 2;
                    if lhs_own {
                        dst = lhs;
                        if rhs_own { tmp_used &= ~(1 << ((rhs - 2) as u32)); }
                    } else if rhs_own {
                        dst = rhs;
                    } else {
                        if (tmp_used & 1) == 0 { dst = 2; tmp_used |= 1; }
                        else { dst = 3; tmp_used |= 2; }
                    }
                    if is64 {
                        if tk.kind == VFP_ADD { vec_vaddpd_rr(a, dst, lhs, rhs); }
                        else if tk.kind == VFP_SUB { vec_vsubpd_rr(a, dst, lhs, rhs); }
                        else if tk.kind == VFP_MUL { vec_vmulpd_rr(a, dst, lhs, rhs); }
                        else { vec_vdivpd_rr(a, dst, lhs, rhs); }
                    } else {
                        if tk.kind == VFP_ADD { vec_vaddps_rr(a, dst, lhs, rhs); }
                        else if tk.kind == VFP_SUB { vec_vsubps_rr(a, dst, lhs, rhs); }
                        else if tk.kind == VFP_MUL { vec_vmulps_rr(a, dst, lhs, rhs); }
                        else { vec_vdivps_rr(a, dst, lhs, rhs); }
                    }
                    stk[sp] = dst;
                    stk_own[sp] = true;
                    sp += 1;
                }
            }
            if is64 { vec_vmovupd_st(a, RDI, disp, stk[0]); }
            else { vec_vmovups_st(a, RDI, disp, stk[0]); }
        }
        x64_add_ri(a, true, RDI, 64);
        if src0_r != RDI { x64_add_ri(a, true, src0_r, 64); }
        if plan.nloads == 2 && src1_r != RDI && src1_r != src0_r { x64_add_ri(a, true, src1_r, 64); }
        x64_add_ri(a, true, RAX, step as! i32);
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_B, more_lbl);
        vec_vzeroupper(a);
        vec_store_gp(a, vs, offsets, plan.iv64, plan.cursor, RAX, rdi_off, r11_off);
    }

    if allow_exact_exit {
        // Reload original limit and jump straight to loop_end_lbl if RAX == limit (0 remainder iters!).
        if plan.limit_is_const {
            x64_mov_ri_opt(a, plan.iv64, RCX, plan.limit_const);
        } else {
            vec_load_gp(a, vs, offsets, plan.iv64, RCX, plan.limit_loc, rdi_off, r11_off);
        }
        x64_cmp_rr(a, true, RAX, RCX);
        x64_jcc(a, CC_NE, scalar_lbl);
        if save_r11 { x64_pop(a, R11); }
        if save_rdi { x64_pop(a, RDI); }
        x64_jmp(a, loop_end_lbl);
    }

    x64_bind(a, scalar_lbl);
    if save_r11 { x64_pop(a, R11); }
    if save_rdi { x64_pop(a, RDI); }
    vs_bound_kill(vs, plan.cursor);
    if plan.kind <= VEC_F32_MAP { vs_bound_kill(vs, plan.acc); }
}
