namespace wfast;

import std;
import binary;
import types.error;
import types.features;
import types.types;
import types.parallel;
import decode.module;
import decode.decoder;
import validate.validator;
import validate.streaming;
import aot.x64_asm;
import aot.x64_dce;
import aot.x64_parallel;
import aot.x64_codegen;
import aot.x64_vreg;
import aot.x64_host;
import aot.store_layout;
import aot.store_calls;
import aot.store_segments;
import aot.store_encode;
import aot.store_metadata;
import aot.store_compile;
import aot.store_elf;
import aot.pgo;

const FV_IMM: u8 = 0;
const FV_LOCAL: u8 = 1;
const FV_REG: u8 = 2;
const FV_XMM: u8 = 3;
const FV_STACK: u8 = 4;
const FV_CMP: u8 = 5;

// Scratch GP register pool (never R10/R11 temps, never RBX/RBP/RSP/R12..R15).
let FS_REGS: u8[7] = [waot::RAX, waot::RCX, waot::RDX, waot::RSI, waot::RDI, waot::R8, waot::R9];

struct FastVal {
    kind: u8 = 0,
    is64: bool = false,
    is_v128: bool = false,
    reg: u8 = 0,
    loc: u32 = 0,
    imm: u64 = 0,
}

struct FastBlk {
    kind: u8 = 0, // 0=fn, 1=block, 2=loop, 3=if
    param_bytes: i32 = 0,
    res_bytes: i32 = 0,
    param_v128: bool = false,
    res_v128: bool = false,
    entry_phys: i32 = 0,
    entry_sp: i32 = 0,
    start_lbl: i64 = -1,
    end_lbl: i64 = -1,
    else_lbl: i64 = -1,
    has_else: bool = false,
    saved_unreach: bool = false,
}

root struct FastState {
    vals: FastVal[>..] = [],
    sp: i32 = 0,
    phys_bytes: i32 = 0,
    reg_mask: u32 = 0,
    xmm_mask: u32 = 0,
    has_cmp: bool = false,
    unreach: bool = false,
    frame_bytes: i32 = 0,
    incoming_bytes: i32 = 0,
    loc_disp: i32[>..] = [],
    loc_is64: bool[>..] = [],
    loc_v128: bool[>..] = [],
    blks: FastBlk[>..] = [],
}

fn fs_uleb32(raw: const u8[:], pos: i64&) -> u32 {
    let b0 = raw[pos];
    pos += 1;
    if (b0 & 0x80) == 0 { return b0 as u32; }
    var res: u32 = (b0 & 0x7f) as u32;
    var sh: u32 = 7;
    loop {
        let b = raw[pos];
        pos += 1;
        res |= ((b & 0x7f) as u32) << sh;
        if (b & 0x80) == 0 { return res; }
        sh += 7;
    }
}

fn fs_uleb64(raw: const u8[:], pos: i64&) -> u64 {
    let b0 = raw[pos];
    pos += 1;
    if (b0 & 0x80) == 0 { return b0 as u64; }
    var res: u64 = (b0 & 0x7f) as u64;
    var sh: u32 = 7;
    loop {
        let b = raw[pos];
        pos += 1;
        res |= ((b & 0x7f) as u64) << sh;
        if (b & 0x80) == 0 { return res; }
        sh += 7;
    }
}

fn fs_sleb32(raw: const u8[:], pos: i64&) -> i32 {
    let b0 = raw[pos];
    pos += 1;
    if (b0 & 0x80) == 0 {
        return if (b0 & 0x40) != 0 { ((b0 as u32) | 0xffffff80) as! i32 } else { b0 as i32 };
    }
    var res: u32 = (b0 & 0x7f) as u32;
    var sh: u32 = 7;
    loop {
        let b = raw[pos];
        pos += 1;
        res |= ((b & 0x7f) as u32) << sh;
        sh += 7;
        if (b & 0x80) == 0 {
            if sh < 32 && (b & 0x40) != 0 { res |= 0xffffffff << sh; }
            return res as! i32;
        }
    }
}

fn fs_sleb64(raw: const u8[:], pos: i64&) -> i64 {
    let b0 = raw[pos];
    pos += 1;
    if (b0 & 0x80) == 0 {
        return if (b0 & 0x40) != 0 { ((b0 as u64) | 0xffffffffffffff80) as! i64 } else { b0 as i64 };
    }
    var res: u64 = (b0 & 0x7f) as u64;
    var sh: u32 = 7;
    loop {
        let b = raw[pos];
        pos += 1;
        res |= ((b & 0x7f) as u64) << sh;
        sh += 7;
        if (b & 0x80) == 0 {
            if sh < 64 && (b & 0x40) != 0 { res |= 0xffffffffffffffff << sh; }
            return res as! i64;
        }
    }
}

fn fs_memarg(raw: const u8[:], pos: i64&, wide: bool) -> u64, u32 {
    let flags = fs_uleb32(raw, pos);
    let mem: u32 = if (flags & 0x40) != 0 { fs_uleb32(raw, pos) } else { 0 };
    let off: u64 = if wide { fs_uleb64(raw, pos) } else { fs_uleb32(raw, pos) as u64 };
    return off, mem;
}

fn fs_fits_i32(v: u64, is64: bool) -> bool {
    if !is64 { return true; }
    let s = v as! i64;
    return s >= -2147483648 && s <= 2147483647;
}

fn fs_reg_bit(r: u8) -> u32 { return (1 as u32) << (r as u32); }

fn fs_push_val(st: FastState&, v: FastVal) {
    if (st.sp as i64) >= st.vals.len { st.vals.push(v); }
    else { st.vals[st.sp] = v; }
    st.sp += 1;
}

fn fs_flush_raw(a: waot::X64Asm&, st: FastState&, count: i32) {
    if count <= 0 { return; }
    for i in 0..count {
        let v = st.vals[i];
        if v.kind == FV_STACK { continue; }
        if v.kind == FV_REG {
            waot::x64_push(a, v.reg);
            st.reg_mask &= ~fs_reg_bit(v.reg);
            st.phys_bytes += 8;
            st.vals[i] = FastVal { kind: FV_STACK, is64: v.is64, .. };
        } else if v.kind == FV_IMM {
            if fs_fits_i32(v.imm, true) {
                waot::x64_push_imm32(a, v.imm as! i32);
            } else {
                // R11 is never live across fs_flush_raw; preserves R10 for live mem addr / fs_mat_cmp / stack rhs.
                waot::x64_mov_ri64(a, waot::R11, v.imm);
                waot::x64_push(a, waot::R11);
            }
            st.phys_bytes += 8;
            st.vals[i] = FastVal { kind: FV_STACK, is64: v.is64, .. };
        } else if v.kind == FV_LOCAL {
            waot::x64_push_m(a, waot::RBP, st.loc_disp[v.loc]);
            st.phys_bytes += 8;
            st.vals[i] = FastVal { kind: FV_STACK, is64: v.is64, .. };
        } else if v.kind == FV_XMM {
            if v.is_v128 {
                waot::x64_sub_ri(a, true, waot::RSP, 16);
                waot::x64_movdqu_mr(a, waot::RSP, 0, v.reg);
                st.phys_bytes += 16;
                st.vals[i] = FastVal { kind: FV_STACK, is_v128: true, .. };
            } else {
                waot::x64_sub_ri(a, true, waot::RSP, 8);
                if v.is64 { waot::x64_movsd_mr(a, waot::RSP, 0, v.reg); }
                else { waot::x64_movss_mr(a, waot::RSP, 0, v.reg); }
                st.phys_bytes += 8;
                st.vals[i] = FastVal { kind: FV_STACK, is64: v.is64, .. };
            }
            st.xmm_mask &= ~fs_reg_bit(v.reg);
        }
    }
}

fn fs_mat_cmp(a: waot::X64Asm&, st: FastState&) {
    if !st.has_cmp { return; }
    st.has_cmp = false;
    if st.sp <= 0 { return; }
    let top = st.sp - 1;
    if st.vals[top].kind != FV_CMP { return; }
    let cc = st.vals[top].reg;
    var r: i32 = -1;
    for cand in FS_REGS {
        if (st.reg_mask & fs_reg_bit(cand)) == 0 { r = cand as i32; break; }
    }
    if r < 0 {
        // Materialize into R10 first (preserves flags!), then flush stack below top.
        waot::x64_setcc(a, cc, waot::R10);
        waot::x64_movzx_r8(a, waot::R10, waot::R10);
        st.sp -= 1;
        fs_flush_raw(a, st, st.sp);
        waot::x64_push(a, waot::R10);
        st.phys_bytes += 8;
        fs_push_val(st, FastVal { kind: FV_STACK, is64: false, .. });
        return;
    }
    let ru = r as! u8;
    waot::x64_setcc(a, cc, ru);
    waot::x64_movzx_r8(a, ru, ru);
    st.reg_mask |= fs_reg_bit(ru);
    st.vals[top] = FastVal { kind: FV_REG, is64: false, reg: ru, .. };
}

fn fs_flush_n(a: waot::X64Asm&, st: FastState&, count: i32) {
    if count <= 0 { return; }
    if st.has_cmp && count >= st.sp { fs_mat_cmp(a, st); }
    fs_flush_raw(a, st, count);
}

fn fs_flush_all(a: waot::X64Asm&, st: FastState&) {
    fs_flush_n(a, st, st.sp);
}

fn fs_alloc_reg(a: waot::X64Asm&, st: FastState&, avoid: u32 = 0) -> u8 {
    let used = st.reg_mask | avoid;
    for cand in FS_REGS {
        if (used & fs_reg_bit(cand)) == 0 {
            st.reg_mask |= fs_reg_bit(cand);
            return cand;
        }
    }
    fs_flush_all(a, st);
    let used2 = st.reg_mask | avoid;
    for cand in FS_REGS {
        if (used2 & fs_reg_bit(cand)) == 0 {
            st.reg_mask |= fs_reg_bit(cand);
            return cand;
        }
    }
    // Unreachable: fs_flush_all clears every scratch reg outside avoid; fail loudly instead of silently clobbering RAX.
    exit(1);
    return waot::RAX;
}

fn fs_alloc_xmm(a: waot::X64Asm&, st: FastState&, avoid: u32 = 0) -> u8 {
    let used = st.xmm_mask | avoid;
    for x in 0..7 {
        let xu = x as! u8;
        if (used & fs_reg_bit(xu)) == 0 {
            st.xmm_mask |= fs_reg_bit(xu);
            return xu;
        }
    }
    fs_flush_all(a, st);
    let used2 = st.xmm_mask | avoid;
    for x in 0..7 {
        let xu = x as! u8;
        if (used2 & fs_reg_bit(xu)) == 0 {
            st.xmm_mask |= fs_reg_bit(xu);
            return xu;
        }
    }
    // Unreachable: fs_flush_all clears every XMM scratch reg outside avoid; fail loudly instead of silently clobbering XMM0.
    exit(1);
    return 0;
}

// Pop top scalar value into an owned scratch GP register (caller owns its bit in reg_mask).
fn fs_pop_gp(a: waot::X64Asm&, st: FastState&, is64: bool) -> u8 {
    if st.has_cmp { fs_mat_cmp(a, st); }
    st.sp -= 1;
    let v = st.vals[st.sp];
    if v.kind == FV_REG { return v.reg; }
    let r = fs_alloc_reg(a, st);
    if v.kind == FV_IMM {
        waot::x64_mov_ri_opt(a, is64, r, if is64 { v.imm } else { v.imm & 0xffffffff });
    } else if v.kind == FV_LOCAL {
        waot::x64_mov_rm(a, is64, r, waot::RBP, st.loc_disp[v.loc]);
    } else if v.kind == FV_STACK {
        waot::x64_pop(a, r);
        st.phys_bytes -= 8;
    } else if v.kind == FV_XMM {
        if is64 { waot::x64_movq_gpr_xmm(a, r, v.reg); }
        else { waot::x64_movd_gpr_xmm(a, r, v.reg); }
        st.xmm_mask &= ~fs_reg_bit(v.reg);
    }
    return r;
}

// Pop top scalar value into a specific register `dst` (not necessarily in FS_REGS, e.g. R10/R11/RDI/RCX).
fn fs_pop_into(a: waot::X64Asm&, st: FastState&, dst: u8, is64: bool) {
    if st.has_cmp { fs_mat_cmp(a, st); }
    st.sp -= 1;
    let v = st.vals[st.sp];
    if v.kind == FV_REG {
        st.reg_mask &= ~fs_reg_bit(v.reg);
        if v.reg != dst || !is64 { waot::x64_mov_rr(a, is64, dst, v.reg); }
    } else if v.kind == FV_IMM {
        waot::x64_mov_ri_opt(a, is64, dst, if is64 { v.imm } else { v.imm & 0xffffffff });
    } else if v.kind == FV_LOCAL {
        waot::x64_mov_rm(a, is64, dst, waot::RBP, st.loc_disp[v.loc]);
    } else if v.kind == FV_STACK {
        waot::x64_pop(a, dst);
        if !is64 { waot::x64_mov_rr(a, false, dst, dst); }
        st.phys_bytes -= 8;
    } else if v.kind == FV_XMM {
        if is64 { waot::x64_movq_gpr_xmm(a, dst, v.reg); }
        else { waot::x64_movd_gpr_xmm(a, dst, v.reg); }
        st.xmm_mask &= ~fs_reg_bit(v.reg);
    }
}

// Pop top FP/v128 value into an owned scratch XMM register (0..6).
fn fs_pop_xmm(a: waot::X64Asm&, st: FastState&, is64: bool, is_v128: bool) -> u8 {
    if st.has_cmp { fs_mat_cmp(a, st); }
    st.sp -= 1;
    let v = st.vals[st.sp];
    if v.kind == FV_XMM { return v.reg; }
    let x = fs_alloc_xmm(a, st);
    if v.kind == FV_STACK {
        if is_v128 {
            waot::x64_movdqu_rm(a, x, waot::RSP, 0);
            waot::x64_add_ri(a, true, waot::RSP, 16);
            st.phys_bytes -= 16;
        } else {
            if is64 { waot::x64_movsd_rm(a, x, waot::RSP, 0); }
            else { waot::x64_movss_rm(a, x, waot::RSP, 0); }
            waot::x64_add_ri(a, true, waot::RSP, 8);
            st.phys_bytes -= 8;
        }
    } else if v.kind == FV_LOCAL {
        if is_v128 { waot::x64_movdqu_rm(a, x, waot::RBP, st.loc_disp[v.loc]); }
        else if is64 { waot::x64_movsd_rm(a, x, waot::RBP, st.loc_disp[v.loc]); }
        else { waot::x64_movss_rm(a, x, waot::RBP, st.loc_disp[v.loc]); }
    } else if v.kind == FV_REG {
        if is64 { waot::x64_movq_xmm_gpr(a, x, v.reg); }
        else { waot::x64_movd_xmm_gpr(a, x, v.reg); }
        st.reg_mask &= ~fs_reg_bit(v.reg);
    } else if v.kind == FV_IMM {
        waot::x64_mov_ri_opt(a, is64, waot::R10, v.imm);
        if is64 { waot::x64_movq_xmm_gpr(a, x, waot::R10); }
        else { waot::x64_movd_xmm_gpr(a, x, waot::R10); }
    }
    return x;
}

// Before overwriting local `loc`, materialize any cached FV_LOCAL(loc) entries on st.vals.
fn fs_save_local(a: waot::X64Asm&, st: FastState&, loc: u32) {
    for i in 0..st.sp {
        if st.vals[i].kind == FV_LOCAL && st.vals[i].loc == loc {
            let is64 = st.vals[i].is64;
            var free_r: i32 = -1;
            for cand in FS_REGS {
                if (st.reg_mask & fs_reg_bit(cand)) == 0 { free_r = cand as i32; break; }
            }
            if free_r >= 0 {
                let ru = free_r as! u8;
                waot::x64_mov_rm(a, is64, ru, waot::RBP, st.loc_disp[loc]);
                st.reg_mask |= fs_reg_bit(ru);
                st.vals[i] = FastVal { kind: FV_REG, is64: is64, reg: ru, .. };
            } else {
                fs_flush_all(a, st);
                return;
            }
        }
    }
}

// Emit bounds-checked memory 0 address into R10 (ready for [R12 + R10 + disp]).
// Returns disp32 to fold into memory operand (0 when off was folded into R10).
fn fs_emit_mem_addr(a: waot::X64Asm&, st: FastState&, wide: bool, off: u64, width: u64, bounds_lbl: i64) -> i32 {
    fs_pop_into(a, st, waot::R10, wide);
    if !wide {
        let end_off = off + width;
        if end_off <= 0x7fffffff {
            waot::x64_lea_disp(a, waot::R11, waot::R10, end_off as i32);
            waot::x64_cmp_rr(a, true, waot::R11, waot::R13);
            waot::x64_jcc(a, waot::CC_A, bounds_lbl);
            return off as i32;
        }
        waot::x64_mov_ri64(a, waot::R11, end_off);
        waot::x64_add_rr(a, true, waot::R11, waot::R10);
        waot::x64_jcc(a, waot::CC_B, bounds_lbl);
        waot::x64_cmp_rr(a, true, waot::R11, waot::R13);
        waot::x64_jcc(a, waot::CC_A, bounds_lbl);
        if off <= 0x7fffffff { return off as i32; }
        waot::x64_mov_ri64(a, waot::R11, off);
        waot::x64_add_rr(a, true, waot::R10, waot::R11);
        return 0;
    }
    // Memory64: exact u64 wrap checks. Fold small offsets into [R12 + R10 + off].
    if off <= 0x7fffffff - width {
        let end_off = (off + width) as i32;
        waot::x64_mov_rr(a, true, waot::R11, waot::R10);
        waot::x64_add_ri(a, true, waot::R11, end_off);
        waot::x64_jcc(a, waot::CC_B, bounds_lbl);
        waot::x64_cmp_rr(a, true, waot::R11, waot::R13);
        waot::x64_jcc(a, waot::CC_A, bounds_lbl);
        return off as i32;
    }
    if off > 0 {
        if off <= 0x7fffffff {
            waot::x64_add_ri(a, true, waot::R10, off as i32);
        } else {
            waot::x64_mov_ri64(a, waot::R11, off);
            waot::x64_add_rr(a, true, waot::R10, waot::R11);
        }
        waot::x64_jcc(a, waot::CC_B, bounds_lbl);
    }
    waot::x64_mov_rr(a, true, waot::R11, waot::R10);
    waot::x64_add_ri(a, true, waot::R11, width as i32);
    waot::x64_jcc(a, waot::CC_B, bounds_lbl);
    waot::x64_cmp_rr(a, true, waot::R11, waot::R13);
    waot::x64_jcc(a, waot::CC_A, bounds_lbl);
    return 0;
}

fn fs_emit_bin_alu(a: waot::X64Asm&, st: FastState&, is64: bool, alu_op: u8, alu_sub: u8, rm_op: u8) {
    if st.has_cmp { fs_mat_cmp(a, st); }
    let rhs = st.vals[st.sp - 1];
    st.sp -= 1;
    if rhs.kind == FV_STACK {
        waot::x64_pop(a, waot::R10);
        st.phys_bytes -= 8;
        let lhs_reg = fs_pop_gp(a, st, is64);
        waot::x64_alu_rr(a, is64, alu_op, lhs_reg, waot::R10);
        fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: lhs_reg, .. });
        return;
    }
    let lhs_reg = fs_pop_gp(a, st, is64);
    if rhs.kind == FV_IMM && fs_fits_i32(rhs.imm, is64) {
        waot::x64_alu_ri(a, is64, alu_sub, lhs_reg, rhs.imm as! i32);
    } else if rhs.kind == FV_LOCAL {
        waot::x64_alu_rm(a, is64, rm_op, lhs_reg, waot::RBP, st.loc_disp[rhs.loc]);
    } else if rhs.kind == FV_REG {
        waot::x64_alu_rr(a, is64, alu_op, lhs_reg, rhs.reg);
        st.reg_mask &= ~fs_reg_bit(rhs.reg);
    } else if rhs.kind == FV_IMM {
        waot::x64_mov_ri64(a, waot::R10, rhs.imm);
        waot::x64_alu_rr(a, is64, alu_op, lhs_reg, waot::R10);
    }
    fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: lhs_reg, .. });
}

fn fs_emit_cmp(a: waot::X64Asm&, st: FastState&, is64: bool, cc: u8) {
    if st.has_cmp { fs_mat_cmp(a, st); }
    let rhs = st.vals[st.sp - 1];
    st.sp -= 1;
    if rhs.kind == FV_STACK {
        waot::x64_pop(a, waot::R10);
        st.phys_bytes -= 8;
        let lhs_reg = fs_pop_gp(a, st, is64);
        waot::x64_cmp_rr(a, is64, lhs_reg, waot::R10);
        st.reg_mask &= ~fs_reg_bit(lhs_reg);
        fs_push_val(st, FastVal { kind: FV_CMP, is64: false, reg: cc, .. });
        st.has_cmp = true;
        return;
    }
    let lhs_reg = fs_pop_gp(a, st, is64);
    if rhs.kind == FV_IMM && fs_fits_i32(rhs.imm, is64) {
        if rhs.imm == 0 && (cc == waot::CC_E || cc == waot::CC_NE) {
            waot::x64_test_rr(a, is64, lhs_reg, lhs_reg);
        } else {
            waot::x64_cmp_ri(a, is64, lhs_reg, rhs.imm as! i32);
        }
    } else if rhs.kind == FV_LOCAL {
        waot::x64_alu_rm(a, is64, 0x3b, lhs_reg, waot::RBP, st.loc_disp[rhs.loc]);
    } else if rhs.kind == FV_REG {
        waot::x64_cmp_rr(a, is64, lhs_reg, rhs.reg);
        st.reg_mask &= ~fs_reg_bit(rhs.reg);
    } else if rhs.kind == FV_IMM {
        waot::x64_mov_ri64(a, waot::R10, rhs.imm);
        waot::x64_cmp_rr(a, is64, lhs_reg, waot::R10);
    }
    st.reg_mask &= ~fs_reg_bit(lhs_reg);
    fs_push_val(st, FastVal { kind: FV_CMP, is64: false, reg: cc, .. });
    st.has_cmp = true;
}

fn fs_emit_shift(a: waot::X64Asm&, st: FastState&, is64: bool, sub: u8) {
    if st.has_cmp { fs_mat_cmp(a, st); }
    let rhs = st.vals[st.sp - 1];
    if rhs.kind == FV_IMM {
        st.sp -= 1;
        let lhs_reg = fs_pop_gp(a, st, is64);
        let cnt = (rhs.imm & (if is64 { 63 } else { 31 })) as! u8;
        if cnt != 0 { waot::x64_shift_imm(a, is64, sub, lhs_reg, cnt); }
        fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: lhs_reg, .. });
        return;
    }
    fs_flush_n(a, st, st.sp - 2);
    fs_pop_into(a, st, waot::R10, false);
    let lhs_reg = fs_pop_gp(a, st, is64);
    var dst = lhs_reg;
    if dst == waot::RCX {
        waot::x64_mov_rr(a, is64, waot::RAX, waot::RCX);
        st.reg_mask &= ~fs_reg_bit(waot::RCX);
        st.reg_mask |= fs_reg_bit(waot::RAX);
        dst = waot::RAX;
    }
    waot::x64_mov_rr(a, false, waot::RCX, waot::R10);
    waot::x64_shift_cl(a, is64, sub, dst);
    fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: dst, .. });
}

fn fs_emit_div_rem(a: waot::X64Asm&, st: FastState&, is64: bool, signed: bool, is_rem: bool, traps: waot::X64Traps) {
    if st.has_cmp { fs_mat_cmp(a, st); }
    fs_flush_n(a, st, st.sp - 2);
    fs_pop_into(a, st, waot::R10, is64); // divisor in R10
    fs_pop_into(a, st, waot::RAX, is64); // dividend in RAX
    waot::x64_test_rr(a, is64, waot::R10, waot::R10);
    waot::x64_jcc(a, waot::CC_E, traps.divide);
    let done_lbl = waot::x64_new_label(a);
    if signed {
        let ok_lbl = waot::x64_new_label(a);
        waot::x64_cmp_ri(a, is64, waot::R10, -1);
        waot::x64_jcc(a, waot::CC_NE, ok_lbl);
        if is64 {
            waot::x64_mov_ri64(a, waot::R11, 0x8000000000000000);
            waot::x64_cmp_rr(a, true, waot::RAX, waot::R11);
        } else {
            waot::x64_cmp_ri(a, false, waot::RAX, -2147483648);
        }
        if is_rem {
            waot::x64_jcc(a, waot::CC_NE, ok_lbl);
            waot::x64_xor_rr(a, false, waot::RDX, waot::RDX);
            waot::x64_jmp(a, done_lbl);
        } else {
            waot::x64_jcc(a, waot::CC_E, traps.overflow);
        }
        waot::x64_bind(a, ok_lbl);
        if is64 { waot::x64_cqo(a); } else { waot::x64_cdq(a); }
        waot::x64_idiv(a, is64, waot::R10);
    } else {
        waot::x64_xor_rr(a, false, waot::RDX, waot::RDX);
        waot::x64_div(a, is64, waot::R10);
    }
    waot::x64_bind(a, done_lbl);
    let out_r: u8 = if is_rem { waot::RDX } else { waot::RAX };
    st.reg_mask |= fs_reg_bit(out_r);
    fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: out_r, .. });
}

fn fs_emit_fp_convert_u64(a: waot::X64Asm&, st: FastState&, is_f64: bool) {
    if st.has_cmp { fs_mat_cmp(a, st); }
    let src = fs_pop_gp(a, st, true);
    let dst = fs_alloc_xmm(a, st);
    let hi = waot::x64_new_label(a);
    let done = waot::x64_new_label(a);
    waot::x64_test_rr(a, true, src, src);
    waot::x64_jcc(a, waot::CC_L, hi);
    waot::x64_cvtsi2fp(a, true, is_f64, dst, src);
    waot::x64_jmp(a, done);
    waot::x64_bind(a, hi);
    waot::x64_mov_rr(a, true, waot::R10, src);
    waot::x64_shift_imm(a, true, 5, waot::R10, 1); // shr r10, 1
    waot::x64_mov_rr(a, false, waot::R11, src);
    waot::x64_alu_ri(a, false, 4, waot::R11, 1);   // and r11d, 1
    waot::x64_or_rr(a, true, waot::R10, waot::R11);
    waot::x64_cvtsi2fp(a, true, is_f64, dst, waot::R10);
    waot::x64_sse_op(a, if is_f64 { 0xf2 } else { 0xf3 }, 0x58, dst, dst); // addsd/addss dst, dst
    waot::x64_bind(a, done);
    st.reg_mask &= ~fs_reg_bit(src);
    fs_push_val(st, FastVal { kind: FV_XMM, is64: is_f64, is_v128: false, reg: dst, .. });
}

fn fs_pinsrq(a: waot::X64Asm&, xmm: u8, gpr: u8, lane: u8) {
    a.code.push(0x66);
    var rex: u8 = 0x48;
    if xmm >= 8 { rex |= 4; }
    if gpr >= 8 { rex |= 1; }
    a.code.push(rex);
    a.code.push(0x0f);
    a.code.push(0x3a);
    a.code.push(0x22);
    a.code.push(0xc0 | ((xmm & 7) << 3) | (gpr & 7));
    a.code.push(lane);
}

fn fs_block_sig(raw: const u8[:], pos: i64&, m: const wdec::Module&) -> i32, i32, bool, bool, bool {
    let bt = fs_sleb64(raw, pos);
    if bt == -64 { return 0, 0, false, false, true; }
    if bt < 0 {
        let is_v = bt == -5;
        if bt != -1 && bt != -2 && bt != -3 && bt != -4 && bt != -5 {
            return 0, 0, false, false, false;
        }
        return 0, if is_v { 16 } else { 8 }, false, is_v, true;
    }
    let tidx = bt as i64;
    if tidx >= m.subtypes.len { return 0, 0, false, false, false; }
    let ty = m.subtypes[tidx];
    if ty.len1 > 1 || ty.len2 > 1 { return 0, 0, false, false, false; }
    var pb: i32 = 0; var pv = false;
    if ty.len1 == 1 {
        pv = m.val_types[ty.start1].kind == wtype::ValKind.V128;
        pb = if pv { 16 } else { 8 };
    }
    var rb: i32 = 0; var rv = false;
    if ty.len2 == 1 {
        rv = m.val_types[ty.start2].kind == wtype::ValKind.V128;
        rb = if rv { 16 } else { 8 };
    }
    return pb, rb, pv, rv, true;
}

// Compile one already-validated function body directly from raw Wasm bytes into Store ABI 5 x64.
// Returns false if the body uses an uncommon opcode/block shape so caller can fall back cleanly.
fn fast_store_body(
    a: waot::X64Asm&,
    st: FastState&,
    raw: const u8[:],
    m: const wdec::Module&,
    bi: i64,
    func_lbls: const i64[:],
    traps: waot::X64Traps,
    vectors: const u32[:],
    stack_trap: i64,
    memcpy_lbl: i64,
    memcpy_used: bool&,
) -> bool {
    if m.memories.len != 1 || m.imported_memories != 0 || m.memories[0].shared
        || m.memories[0].page_size_log2 != 16 || m.imported_globals != 0 {
        return false;
    }
    let wide = m.memories[0].index_type == wtype::IndexType.I64;
    let body = m.bodies[bi];
    let fn_ty = m.subtypes[m.functions[bi]];
    let fidx = (m.imported_funcs as i64) + bi;

    var pos = body.body_span.start;
    let bend = body.body_span.end;
    let n_decls = fs_uleb32(raw, pos) as i64;

    st.loc_disp.clear();
    st.loc_is64.clear();
    st.loc_v128.clear();
    var arg_bytes: i32 = 0;
    for i in 0..fn_ty.len1 {
        let vk = m.val_types[fn_ty.start1 + i].kind;
        if vk == wtype::ValKind.V128 { arg_bytes += 16; } else { arg_bytes += 8; }
    }
    var p_off = 16 + arg_bytes;
    for i in 0..fn_ty.len1 {
        let vk = m.val_types[fn_ty.start1 + i].kind;
        let is_v = vk == wtype::ValKind.V128;
        let is64 = vk == wtype::ValKind.I64 || vk == wtype::ValKind.F64 || vk == wtype::ValKind.Ref;
        p_off -= if is_v { 16 } else { 8 };
        st.loc_disp.push(p_off);
        st.loc_is64.push(is64);
        st.loc_v128.push(is_v);
    }
    var loc_bytes: i32 = 0;
    for _ in 0..n_decls {
        let cnt = fs_uleb32(raw, pos) as i64;
        let vt = raw[pos];
        pos += 1;
        if vt != 0x7f && vt != 0x7e && vt != 0x7d && vt != 0x7c && vt != 0x7b {
            return false;
        }
        let is_v = vt == 0x7b;
        let is64 = vt == 0x7e || vt == 0x7c;
        let sz: i32 = if is_v { 16 } else { 8 };
        for _ in 0..cnt {
            loc_bytes += sz;
            st.loc_disp.push(-loc_bytes);
            st.loc_is64.push(is64);
            st.loc_v128.push(is_v);
        }
    }
    let frame_bytes = (loc_bytes + 15) & -16;
    var res_slots: i64 = 0;
    var res_v128 = false;
    for i in 0..fn_ty.len2 {
        let vk = m.val_types[fn_ty.start2 + i].kind;
        if vk == wtype::ValKind.V128 { res_slots += 2; res_v128 = true; } else { res_slots += 1; }
    }
    let res_bytes = (res_slots * 8) as i32;

    st.sp = 0;
    st.phys_bytes = 0;
    st.reg_mask = 0;
    st.xmm_mask = 0;
    st.has_cmp = false;
    st.unreach = false;
    st.frame_bytes = frame_bytes;
    st.incoming_bytes = arg_bytes;
    st.blks.clear();

    let epilogue_lbl = waot::x64_new_label(a);
    st.blks.push(FastBlk {
        kind: 0,
        res_bytes: res_bytes,
        res_v128: res_v128 && fn_ty.len2 == 1,
        entry_phys: 0,
        entry_sp: 0,
        end_lbl: epilogue_lbl,
        ..
    });

    // Prologue: Store ABI 5 frame + stack floor check + zero non-param locals.
    waot::x64_bind(a, func_lbls[fidx]);
    waot::x64_push(a, waot::RBP);
    waot::x64_mov_rr(a, true, waot::RBP, waot::RSP);
    let peak_bytes = ((body.stack_peak as i32) * 16) + 512;
    let reserve = frame_bytes + peak_bytes;
    waot::x64_lea_disp(a, waot::R10, waot::RSP, -reserve);
    waot::x64_alu_rm(a, true, 0x3b, waot::R10, waot::R15, 40);
    waot::x64_jcc(a, waot::CC_B, stack_trap);
    if frame_bytes > 0 {
        waot::x64_sub_ri(a, true, waot::RSP, frame_bytes);
        let nq = loc_bytes / 8;
        if nq > 0 && nq <= 8 {
            waot::x64_xor_rr(a, false, waot::RAX, waot::RAX);
            for k in 1..nq + 1 {
                waot::x64_mov_mr(a, true, waot::RBP, -(k * 8), waot::RAX);
            }
        } else if nq > 8 {
            waot::x64_lea_disp(a, waot::RDI, waot::RBP, -loc_bytes);
            waot::x64_mov_ri32(a, waot::RCX, nq as u32);
            waot::x64_xor_rr(a, false, waot::RAX, waot::RAX);
            a.code.append("\xf3\x48\xab"); // rep stosq
        }
    }

    while pos < bend {
        let op = raw[pos];
        pos += 1;

        if st.unreach {
            if op == 0x02 || op == 0x03 || op == 0x04 {
                let pb, rb, pv, rv, ok_sig = fs_block_sig(raw, pos, m);
                if !ok_sig { return false; }
                let bk: u8 = if op == 0x02 { 1 } else if op == 0x03 { 2 } else { 3 };
                st.blks.push(FastBlk {
                    kind: bk,
                    param_bytes: pb,
                    res_bytes: rb,
                    param_v128: pv,
                    res_v128: rv,
                    entry_phys: st.phys_bytes,
                    entry_sp: st.sp,
                    start_lbl: -1,
                    end_lbl: -1,
                    else_lbl: -1,
                    saved_unreach: true,
                    ..
                });
            } else if op == 0x05 {
                let top = st.blks.len - 1;
                if !st.blks[top].saved_unreach {
                    let blk = st.blks[top];
                    waot::x64_bind(a, blk.else_lbl);
                    st.blks[top].has_else = true;
                    st.sp = blk.entry_sp;
                    st.phys_bytes = blk.entry_phys + blk.param_bytes;
                    st.reg_mask = 0;
                    st.xmm_mask = 0;
                    st.has_cmp = false;
                    st.unreach = false;
                    if blk.param_bytes > 0 {
                        fs_push_val(st, FastVal { kind: FV_STACK, is_v128: blk.param_v128, .. });
                    }
                }
            } else if op == 0x0b {
                let blk = st.blks.pop();
                if blk.kind == 0 { break; }
                if !blk.saved_unreach {
                    if blk.kind == 3 && !blk.has_else { waot::x64_bind(a, blk.else_lbl); }
                    waot::x64_bind(a, blk.end_lbl);
                    st.sp = blk.entry_sp;
                    st.phys_bytes = blk.entry_phys + blk.res_bytes;
                    st.reg_mask = 0;
                    st.xmm_mask = 0;
                    st.has_cmp = false;
                    st.unreach = false;
                    if blk.res_bytes > 0 {
                        fs_push_val(st, FastVal { kind: FV_STACK, is_v128: blk.res_v128, .. });
                    }
                }
            } else if op == 0x0c || op == 0x0d || op == 0x10 || op == 0x20 || op == 0x21
                || op == 0x22 || op == 0x23 || op == 0x24 || op == 0x3f || op == 0x40 {
                let _ = fs_uleb32(raw, pos);
            } else if op >= 0x28 && op <= 0x3e {
                let _, _ = fs_memarg(raw, pos, wide);
            } else if op == 0x41 {
                let _ = fs_sleb32(raw, pos);
            } else if op == 0x42 {
                let _ = fs_sleb64(raw, pos);
            } else if op == 0x43 {
                pos += 4;
            } else if op == 0x44 {
                pos += 8;
            } else if op == 0xfc {
                let sub = fs_uleb32(raw, pos);
                if sub == 10 { let _ = fs_uleb32(raw, pos); let _ = fs_uleb32(raw, pos); }
                else if sub == 11 { let _ = fs_uleb32(raw, pos); }
                else { return false; }
            } else if op == 0xfd {
                let sub = fs_uleb32(raw, pos);
                if sub == 0 || sub == 11 { let _, _ = fs_memarg(raw, pos, wide); }
                else if sub == 12 { pos += 16; }
                else if sub == 0x1d || sub == 0x1e { pos += 1; }
                else if sub != 0x0f && sub != 0x12 { return false; }
            } else if op == 0x0e || op == 0x11 || op == 0x12 || op == 0x13 || op == 0x14 || op == 0x15
                || op == 0x1b || op == 0x1c || op == 0x1f || op == 0x08 || op == 0x0a
                || op == 0x25 || op == 0x26 || op == 0xd0 || op == 0xd2 || op >= 0xd0 {
                return false;
            }
            continue;
        }

        // ---- Reachable instruction dispatch ----
        if op == 0x20 { // local.get
            let idx = fs_uleb32(raw, pos);
            if st.loc_v128[idx] {
                if st.has_cmp { fs_mat_cmp(a, st); }
                let x = fs_alloc_xmm(a, st);
                waot::x64_movdqu_rm(a, x, waot::RBP, st.loc_disp[idx]);
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else {
                if st.has_cmp { fs_mat_cmp(a, st); }
                fs_push_val(st, FastVal { kind: FV_LOCAL, is64: st.loc_is64[idx], loc: idx, .. });
            }
        } else if op == 0x21 || op == 0x22 { // local.set / local.tee
            let idx = fs_uleb32(raw, pos);
            let is_tee = op == 0x22;
            if st.has_cmp { fs_mat_cmp(a, st); }
            if st.loc_v128[idx] {
                let x = fs_pop_xmm(a, st, false, true);
                waot::x64_movdqu_mr(a, waot::RBP, st.loc_disp[idx], x);
                if is_tee {
                    fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
                } else {
                    st.xmm_mask &= ~fs_reg_bit(x);
                }
            } else {
                let is64 = st.loc_is64[idx];
                let top_v = st.vals[st.sp - 1];
                st.sp -= 1;
                fs_save_local(a, st, idx);
                let disp = st.loc_disp[idx];
                if top_v.kind == FV_REG {
                    waot::x64_mov_mr(a, true, waot::RBP, disp, top_v.reg);
                    if is_tee {
                        fs_push_val(st, top_v);
                    } else {
                        st.reg_mask &= ~fs_reg_bit(top_v.reg);
                    }
                } else if top_v.kind == FV_IMM && fs_fits_i32(top_v.imm, true) {
                    waot::x64_mov_mi32(a, true, waot::RBP, disp, top_v.imm as! i32);
                    if is_tee { fs_push_val(st, top_v); }
                } else if top_v.kind == FV_IMM {
                    waot::x64_mov_ri64(a, waot::R10, top_v.imm);
                    waot::x64_mov_mr(a, true, waot::RBP, disp, waot::R10);
                    if is_tee { fs_push_val(st, top_v); }
                } else if top_v.kind == FV_LOCAL {
                    if top_v.loc != idx {
                        waot::x64_mov_rm(a, true, waot::R10, waot::RBP, st.loc_disp[top_v.loc]);
                        waot::x64_mov_mr(a, true, waot::RBP, disp, waot::R10);
                    }
                    if is_tee { fs_push_val(st, FastVal { kind: FV_LOCAL, is64: is64, loc: idx, .. }); }
                } else if top_v.kind == FV_XMM {
                    if is64 { waot::x64_movsd_mr(a, waot::RBP, disp, top_v.reg); }
                    else { waot::x64_movss_mr(a, waot::RBP, disp, top_v.reg); }
                    if is_tee { fs_push_val(st, top_v); }
                    else { st.xmm_mask &= ~fs_reg_bit(top_v.reg); }
                } else {
                    waot::x64_pop(a, waot::R10);
                    st.phys_bytes -= 8;
                    waot::x64_mov_mr(a, true, waot::RBP, disp, waot::R10);
                    if is_tee { fs_push_val(st, FastVal { kind: FV_LOCAL, is64: is64, loc: idx, .. }); }
                }
            }
        } else if op == 0x41 { // i32.const
            if st.has_cmp { fs_mat_cmp(a, st); }
            let v = fs_sleb32(raw, pos);
            fs_push_val(st, FastVal { kind: FV_IMM, is64: false, imm: (v as! u32) as u64, .. });
        } else if op == 0x42 { // i64.const
            if st.has_cmp { fs_mat_cmp(a, st); }
            let v = fs_sleb64(raw, pos);
            fs_push_val(st, FastVal { kind: FV_IMM, is64: true, imm: v as! u64, .. });
        } else if op == 0x43 { // f32.const
            if st.has_cmp { fs_mat_cmp(a, st); }
            let bits = binary::u32le(raw, pos);
            pos += 4;
            let x = fs_alloc_xmm(a, st);
            if bits == 0 {
                waot::x64_sse_op(a, 0x66, 0xef, x, x);
            } else {
                waot::x64_mov_ri32(a, waot::R10, bits);
                waot::x64_movd_xmm_gpr(a, x, waot::R10);
            }
            fs_push_val(st, FastVal { kind: FV_XMM, is64: false, reg: x, .. });
        } else if op == 0x44 { // f64.const
            if st.has_cmp { fs_mat_cmp(a, st); }
            let bits = binary::u64le(raw, pos);
            pos += 8;
            let x = fs_alloc_xmm(a, st);
            if bits == 0 {
                waot::x64_sse_op(a, 0x66, 0xef, x, x);
            } else {
                waot::x64_mov_ri64(a, waot::R10, bits);
                waot::x64_movq_xmm_gpr(a, x, waot::R10);
            }
            fs_push_val(st, FastVal { kind: FV_XMM, is64: true, reg: x, .. });
        } else if op == 0x23 { // global.get
            if st.has_cmp { fs_mat_cmp(a, st); }
            let g = fs_uleb32(raw, pos);
            let gt = m.globals[g].ty.value.kind;
            if gt == wtype::ValKind.V128 {
                let x = fs_alloc_xmm(a, st);
                waot::x64_movdqu_rm(a, x, waot::R15, vectors[g] as i32);
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else {
                let r = fs_alloc_reg(a, st);
                let is64 = gt == wtype::ValKind.I64 || gt == wtype::ValKind.F64 || gt == wtype::ValKind.Ref;
                waot::x64_mov_rm(a, is64, r, waot::R14, (g * 8) as i32);
                fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: r, .. });
            }
        } else if op == 0x24 { // global.set
            if st.has_cmp { fs_mat_cmp(a, st); }
            let g = fs_uleb32(raw, pos);
            let gt = m.globals[g].ty.value.kind;
            if gt == wtype::ValKind.V128 {
                let x = fs_pop_xmm(a, st, false, true);
                waot::x64_movdqu_mr(a, waot::R15, vectors[g] as i32, x);
                st.xmm_mask &= ~fs_reg_bit(x);
            } else {
                fs_pop_into(a, st, waot::R10, true);
                waot::x64_mov_mr(a, true, waot::R14, (g * 8) as i32, waot::R10);
            }
        } else if op == 0x01 { // nop
            // nothing
        } else if op == 0x00 { // unreachable
            waot::x64_jmp(a, traps.unreachable);
            st.unreach = true;
            st.reg_mask = 0;
            st.xmm_mask = 0;
            st.has_cmp = false;
        } else if op == 0x1a { // drop
            if st.has_cmp { st.has_cmp = false; st.sp -= 1; }
            else {
                st.sp -= 1;
                let v = st.vals[st.sp];
                if v.kind == FV_REG { st.reg_mask &= ~fs_reg_bit(v.reg); }
                else if v.kind == FV_XMM { st.xmm_mask &= ~fs_reg_bit(v.reg); }
                else if v.kind == FV_STACK {
                    let sz: i32 = if v.is_v128 { 16 } else { 8 };
                    waot::x64_add_ri(a, true, waot::RSP, sz);
                    st.phys_bytes -= sz;
                }
            }
        } else if op == 0x02 || op == 0x03 { // block / loop
            let pb, rb, pv, rv, ok_sig = fs_block_sig(raw, pos, m);
            if !ok_sig { return false; }
            fs_flush_all(a, st);
            let np: i32 = if pb > 0 { 1 } else { 0 };
            let start_lbl = if op == 0x03 { waot::x64_new_label(a) } else { -1 };
            let end_lbl = waot::x64_new_label(a);
            if op == 0x03 { waot::x64_bind(a, start_lbl); }
            st.blks.push(FastBlk {
                kind: if op == 0x02 { 1 } else { 2 },
                param_bytes: pb,
                res_bytes: rb,
                param_v128: pv,
                res_v128: rv,
                entry_phys: st.phys_bytes - pb,
                entry_sp: st.sp - np,
                start_lbl: start_lbl,
                end_lbl: end_lbl,
                ..
            });
        } else if op == 0x04 { // if
            let pb, rb, pv, rv, ok_sig = fs_block_sig(raw, pos, m);
            if !ok_sig { return false; }
            let else_lbl = waot::x64_new_label(a);
            let end_lbl = waot::x64_new_label(a);
            // If condition is FV_CMP and nothing below needs flushing, branch directly on flags!
            var below_clean = true;
            for i in 0..st.sp - 1 {
                if st.vals[i].kind != FV_STACK { below_clean = false; break; }
            }
            if st.has_cmp && below_clean {
                st.has_cmp = false;
                st.sp -= 1;
                let cc = st.vals[st.sp].reg;
                waot::x64_jcc(a, cc ^ 1, else_lbl);
            } else {
                if st.has_cmp { fs_mat_cmp(a, st); }
                fs_pop_into(a, st, waot::R10, false);
                fs_flush_all(a, st);
                waot::x64_test_rr(a, false, waot::R10, waot::R10);
                waot::x64_jcc(a, waot::CC_E, else_lbl);
            }
            let np: i32 = if pb > 0 { 1 } else { 0 };
            st.blks.push(FastBlk {
                kind: 3,
                param_bytes: pb,
                res_bytes: rb,
                param_v128: pv,
                res_v128: rv,
                entry_phys: st.phys_bytes - pb,
                entry_sp: st.sp - np,
                end_lbl: end_lbl,
                else_lbl: else_lbl,
                ..
            });
        } else if op == 0x05 { // else
            fs_flush_all(a, st);
            let top = st.blks.len - 1;
            let blk = st.blks[top];
            waot::x64_jmp(a, blk.end_lbl);
            waot::x64_bind(a, blk.else_lbl);
            st.blks[top].has_else = true;
            st.sp = blk.entry_sp;
            st.phys_bytes = blk.entry_phys + blk.param_bytes;
            st.reg_mask = 0;
            st.xmm_mask = 0;
            st.has_cmp = false;
            if blk.param_bytes > 0 {
                fs_push_val(st, FastVal { kind: FV_STACK, is_v128: blk.param_v128, .. });
            }
        } else if op == 0x0b { // end
            let blk = st.blks.pop();
            if blk.kind == 0 {
                fs_flush_all(a, st);
                break;
            }
            fs_flush_all(a, st);
            if blk.kind == 3 && !blk.has_else { waot::x64_bind(a, blk.else_lbl); }
            waot::x64_bind(a, blk.end_lbl);
            st.sp = blk.entry_sp;
            st.phys_bytes = blk.entry_phys + blk.res_bytes;
            st.reg_mask = 0;
            st.xmm_mask = 0;
            st.has_cmp = false;
            if blk.res_bytes > 0 {
                fs_push_val(st, FastVal { kind: FV_STACK, is_v128: blk.res_v128, .. });
            }
        } else if op == 0x0c || op == 0x0f { // br / return
            let depth: i64 = if op == 0x0f { st.blks.len - 1 } else { fs_uleb32(raw, pos) as i64 };
            let target = st.blks[st.blks.len - 1 - depth];
            let ta = if target.kind == 2 { target.param_bytes } else { target.res_bytes };
            let tv = if target.kind == 2 { target.param_v128 } else { target.res_v128 };
            let tl = if target.kind == 2 { target.start_lbl } else { target.end_lbl };
            if target.kind == 0 && ta > 16 {
                // Multi-result return: flush and copy top ta bytes to entry_phys = 0
                fs_flush_all(a, st);
                if st.phys_bytes != ta {
                    let nq = ta / 8;
                    for k in 0..nq {
                        let off = ((nq - 1 - k) * 8) as i32;
                        waot::x64_mov_rm(a, true, waot::R10, waot::RSP, off);
                        waot::x64_mov_mr(a, true, waot::RBP, -(st.frame_bytes + ta) + off, waot::R10);
                    }
                    waot::x64_lea_disp(a, waot::RSP, waot::RBP, -(st.frame_bytes + ta));
                }
                waot::x64_jmp(a, tl);
            } else {
                if ta == 8 {
                    fs_pop_into(a, st, waot::R10, true);
                } else if ta == 16 && tv {
                    let x = fs_pop_xmm(a, st, false, true);
                    if x != 0 { waot::x64_sse_op(a, 0x66, 0x6f, 0, x); }
                } else if ta == 16 {
                    fs_pop_into(a, st, waot::R11, true);
                    fs_pop_into(a, st, waot::R10, true);
                }
                if st.phys_bytes != target.entry_phys {
                    waot::x64_lea_disp(a, waot::RSP, waot::RBP, -(st.frame_bytes + target.entry_phys));
                }
                if ta == 8 {
                    waot::x64_push(a, waot::R10);
                } else if ta == 16 && tv {
                    waot::x64_sub_ri(a, true, waot::RSP, 16);
                    waot::x64_movdqu_mr(a, waot::RSP, 0, 0);
                } else if ta == 16 {
                    waot::x64_push(a, waot::R10);
                    waot::x64_push(a, waot::R11);
                }
                waot::x64_jmp(a, tl);
            }
            st.unreach = true;
            st.reg_mask = 0;
            st.xmm_mask = 0;
            st.has_cmp = false;
        } else if op == 0x0d { // br_if
            let depth = fs_uleb32(raw, pos) as i64;
            let target = st.blks[st.blks.len - 1 - depth];
            let ta = if target.kind == 2 { target.param_bytes } else { target.res_bytes };
            let tv = if target.kind == 2 { target.param_v128 } else { target.res_v128 };
            let tl = if target.kind == 2 { target.start_lbl } else { target.end_lbl };
            var below_clean = true;
            for i in 0..st.sp - 1 {
                if st.vals[i].kind != FV_STACK { below_clean = false; break; }
            }
            var cc: u8 = waot::CC_NE;
            if st.has_cmp && below_clean {
                st.has_cmp = false;
                st.sp -= 1;
                cc = st.vals[st.sp].reg;
            } else {
                if st.has_cmp { fs_mat_cmp(a, st); }
                fs_pop_into(a, st, waot::R10, false);
                fs_flush_all(a, st);
                waot::x64_test_rr(a, false, waot::R10, waot::R10);
                cc = waot::CC_NE;
            }
            if st.phys_bytes == target.entry_phys + ta {
                waot::x64_jcc(a, cc, tl);
            } else if target.kind == 0 && ta > 16 {
                let skip = waot::x64_new_label(a);
                waot::x64_jcc(a, cc ^ 1, skip);
                let nq = ta / 8;
                for k in 0..nq {
                    let off = ((nq - 1 - k) * 8) as i32;
                    waot::x64_mov_rm(a, true, waot::R10, waot::RSP, off);
                    waot::x64_mov_mr(a, true, waot::RBP, -(st.frame_bytes + ta) + off, waot::R10);
                }
                waot::x64_lea_disp(a, waot::RSP, waot::RBP, -(st.frame_bytes + ta));
                waot::x64_jmp(a, tl);
                waot::x64_bind(a, skip);
            } else {
                let skip = waot::x64_new_label(a);
                waot::x64_jcc(a, cc ^ 1, skip);
                if ta == 8 { waot::x64_mov_rm(a, true, waot::RAX, waot::RSP, 0); }
                else if ta == 16 && tv { waot::x64_movdqu_rm(a, 0, waot::RSP, 0); }
                else if ta == 16 {
                    waot::x64_mov_rm(a, true, waot::RDX, waot::RSP, 0);
                    waot::x64_mov_rm(a, true, waot::RAX, waot::RSP, 8);
                }
                waot::x64_lea_disp(a, waot::RSP, waot::RBP, -(st.frame_bytes + target.entry_phys));
                if ta == 8 { waot::x64_push(a, waot::RAX); }
                else if ta == 16 && tv {
                    waot::x64_sub_ri(a, true, waot::RSP, 16);
                    waot::x64_movdqu_mr(a, waot::RSP, 0, 0);
                } else if ta == 16 {
                    waot::x64_push(a, waot::RAX);
                    waot::x64_push(a, waot::RDX);
                }
                waot::x64_jmp(a, tl);
                waot::x64_bind(a, skip);
            }
        } else if op == 0x10 { // call
            let callee = fs_uleb32(raw, pos);
            fs_flush_all(a, st);
            let tidx, ok_t = wdec::mod_func_type_idx(m, callee);
            if !ok_t { return false; }
            let cty = m.subtypes[tidx];
            waot::x64_call(a, func_lbls[callee]);
            var c_in: i32 = 0;
            for i in 0..cty.len1 {
                c_in += if m.val_types[cty.start1 + i].kind == wtype::ValKind.V128 { 16 } else { 8 };
            }
            st.sp -= cty.len1 as i32;
            st.phys_bytes -= c_in;
            for i in 0..cty.len2 {
                let vk = m.val_types[cty.start2 + i].kind;
                let is_v = vk == wtype::ValKind.V128;
                let is64 = vk == wtype::ValKind.I64 || vk == wtype::ValKind.F64 || vk == wtype::ValKind.Ref;
                st.phys_bytes += if is_v { 16 } else { 8 };
                fs_push_val(st, FastVal { kind: FV_STACK, is64: is64, is_v128: is_v, .. });
            }
        } else if op >= 0x28 && op <= 0x35 { // scalar/FP loads
            if st.has_cmp { fs_mat_cmp(a, st); }
            let off, mem = fs_memarg(raw, pos, wide);
            if mem != 0 { return false; }
            let width: u64 = if op == 0x28 || op == 0x2a || op == 0x34 || op == 0x35 { 4 }
                else if op == 0x29 || op == 0x2b { 8 }
                else if op == 0x2c || op == 0x2d || op == 0x30 || op == 0x31 { 1 }
                else { 2 };
            let disp = fs_emit_mem_addr(a, st, wide, off, width, traps.bounds);
            if op == 0x2a || op == 0x2b {
                let x = fs_alloc_xmm(a, st);
                if op == 0x2a { waot::x64_movss_idx_d(a, x, waot::R12, waot::R10, disp); }
                else { waot::x64_movsd_idx_d(a, x, waot::R12, waot::R10, disp); }
                fs_push_val(st, FastVal { kind: FV_XMM, is64: op == 0x2b, reg: x, .. });
            } else {
                let r = fs_alloc_reg(a, st);
                let is64 = op == 0x29 || (op >= 0x30 && op <= 0x35);
                if op == 0x28 || op == 0x35 { waot::x64_load_idx32_d(a, r, waot::R12, waot::R10, disp); }
                else if op == 0x29 { waot::x64_load_idx64_d(a, r, waot::R12, waot::R10, disp); }
                else if op == 0x2c || op == 0x30 { waot::x64_load_idx8_sx_d(a, is64, r, waot::R12, waot::R10, disp); }
                else if op == 0x2d || op == 0x31 { waot::x64_load_idx8_zx_d(a, r, waot::R12, waot::R10, disp); }
                else if op == 0x2e || op == 0x32 { waot::x64_load_idx16_sx_d(a, is64, r, waot::R12, waot::R10, disp); }
                else if op == 0x2f || op == 0x33 { waot::x64_load_idx16_zx_d(a, r, waot::R12, waot::R10, disp); }
                else { waot::x64_load_idx32_sx64_d(a, r, waot::R12, waot::R10, disp); }
                fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: r, .. });
            }
        } else if op >= 0x36 && op <= 0x3e { // scalar/FP stores
            if st.has_cmp { fs_mat_cmp(a, st); }
            let off, mem = fs_memarg(raw, pos, wide);
            if mem != 0 { return false; }
            let width: u64 = if op == 0x36 || op == 0x38 || op == 0x3e { 4 }
                else if op == 0x37 || op == 0x39 { 8 }
                else if op == 0x3a || op == 0x3c { 1 }
                else { 2 };
            if op == 0x38 || op == 0x39 {
                let x = fs_pop_xmm(a, st, op == 0x39, false);
                let disp = fs_emit_mem_addr(a, st, wide, off, width, traps.bounds);
                if op == 0x38 { waot::x64_movss_store_idx_d(a, waot::R12, waot::R10, x, disp); }
                else { waot::x64_movsd_store_idx_d(a, waot::R12, waot::R10, x, disp); }
                st.xmm_mask &= ~fs_reg_bit(x);
            } else {
                let val_r = fs_pop_gp(a, st, op == 0x37);
                let disp = fs_emit_mem_addr(a, st, wide, off, width, traps.bounds);
                if op == 0x36 || op == 0x3e { waot::x64_store_idx32_d(a, waot::R12, waot::R10, val_r, disp); }
                else if op == 0x37 { waot::x64_store_idx64_d(a, waot::R12, waot::R10, val_r, disp); }
                else if op == 0x3a || op == 0x3c { waot::x64_store_idx8_d(a, waot::R12, waot::R10, val_r, disp); }
                else { waot::x64_store_idx16_d(a, waot::R12, waot::R10, val_r, disp); }
                st.reg_mask &= ~fs_reg_bit(val_r);
            }
        } else if op == 0x3f { // memory.size
            if st.has_cmp { fs_mat_cmp(a, st); }
            let mem = fs_uleb32(raw, pos);
            if mem != 0 { return false; }
            let r = fs_alloc_reg(a, st);
            waot::x64_mov_rr(a, true, r, waot::R13);
            waot::x64_shift_imm(a, true, 5, r, 16);
            fs_push_val(st, FastVal { kind: FV_REG, is64: wide, reg: r, .. });
        } else if op == 0x40 { // memory.grow
            let mem = fs_uleb32(raw, pos);
            if mem != 0 { return false; }
            fs_flush_all(a, st);
            waot::store_grow(a, wide, 0);
            st.vals[st.sp - 1] = FastVal { kind: FV_STACK, is64: wide, .. };
        } else if op == 0x45 { // i32.eqz
            if st.has_cmp {
                st.vals[st.sp - 1].reg ^= 1;
            } else {
                let r = fs_pop_gp(a, st, false);
                waot::x64_test_rr(a, false, r, r);
                st.reg_mask &= ~fs_reg_bit(r);
                fs_push_val(st, FastVal { kind: FV_CMP, is64: false, reg: waot::CC_E, .. });
                st.has_cmp = true;
            }
        } else if op == 0x50 { // i64.eqz
            if st.has_cmp { fs_mat_cmp(a, st); }
            let r = fs_pop_gp(a, st, true);
            waot::x64_test_rr(a, true, r, r);
            st.reg_mask &= ~fs_reg_bit(r);
            fs_push_val(st, FastVal { kind: FV_CMP, is64: false, reg: waot::CC_E, .. });
            st.has_cmp = true;
        } else if op >= 0x46 && op <= 0x4f { // i32 cmp
            let ccs: u8[10] = [waot::CC_E, waot::CC_NE, waot::CC_L, waot::CC_B, waot::CC_G, waot::CC_A, waot::CC_LE, waot::CC_BE, waot::CC_GE, waot::CC_AE];
            fs_emit_cmp(a, st, false, ccs[op - 0x46]);
        } else if op >= 0x51 && op <= 0x5a { // i64 cmp
            let ccs: u8[10] = [waot::CC_E, waot::CC_NE, waot::CC_L, waot::CC_B, waot::CC_G, waot::CC_A, waot::CC_LE, waot::CC_BE, waot::CC_GE, waot::CC_AE];
            fs_emit_cmp(a, st, true, ccs[op - 0x51]);
        } else if op >= 0x5b && op <= 0x66 { // f32 / f64 cmp
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op >= 0x61;
            let k = if is64 { op - 0x61 } else { op - 0x5b };
            let rhs = fs_pop_xmm(a, st, is64, false);
            let lhs = fs_pop_xmm(a, st, is64, false);
            if k == 0 || k == 1 {
                // Allocate destination GP register before ucomisd/ucomiss so spilling XMM values cannot clobber flags.
                let r = fs_alloc_reg(a, st);
                if is64 { waot::x64_ucomisd(a, lhs, rhs); } else { waot::x64_ucomiss(a, lhs, rhs); }
                st.xmm_mask &= ~(fs_reg_bit(lhs) | fs_reg_bit(rhs));
                if k == 0 {
                    waot::x64_setcc(a, waot::CC_E, r);
                    waot::x64_setcc(a, waot::CC_NP, waot::R10);
                    waot::x64_and_rr(a, false, r, waot::R10);
                } else {
                    waot::x64_setcc(a, waot::CC_NE, r);
                    waot::x64_setcc(a, waot::CC_P, waot::R10);
                    waot::x64_or_rr(a, false, r, waot::R10);
                }
                waot::x64_movzx_r8(a, r, r);
                fs_push_val(st, FastVal { kind: FV_REG, is64: false, reg: r, .. });
            } else {
                // lt(2): ucomi(rhs, lhs) + CC_A; gt(3): ucomi(lhs, rhs) + CC_A;
                // le(4): ucomi(rhs, lhs) + CC_AE; ge(5): ucomi(lhs, rhs) + CC_AE
                let swap = k == 2 || k == 4;
                let a_x = if swap { rhs } else { lhs };
                let b_x = if swap { lhs } else { rhs };
                if is64 { waot::x64_ucomisd(a, a_x, b_x); } else { waot::x64_ucomiss(a, a_x, b_x); }
                st.xmm_mask &= ~(fs_reg_bit(lhs) | fs_reg_bit(rhs));
                let cc = if k == 2 || k == 3 { waot::CC_A } else { waot::CC_AE };
                fs_push_val(st, FastVal { kind: FV_CMP, is64: false, reg: cc, .. });
                st.has_cmp = true;
            }
        } else if op == 0x6a || op == 0x7c { fs_emit_bin_alu(a, st, op == 0x7c, 0x01, 0, 0x03); } // add
        else if op == 0x6b || op == 0x7d { fs_emit_bin_alu(a, st, op == 0x7d, 0x29, 5, 0x2b); }   // sub
        else if op == 0x71 || op == 0x83 { fs_emit_bin_alu(a, st, op == 0x83, 0x21, 4, 0x23); }   // and
        else if op == 0x72 || op == 0x84 { fs_emit_bin_alu(a, st, op == 0x84, 0x09, 1, 0x0b); }   // or
        else if op == 0x73 || op == 0x85 { fs_emit_bin_alu(a, st, op == 0x85, 0x31, 6, 0x33); }   // xor
        else if op == 0x6c || op == 0x7e { // mul
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op == 0x7e;
            let rhs = st.vals[st.sp - 1];
            st.sp -= 1;
            if rhs.kind == FV_STACK {
                waot::x64_pop(a, waot::R10);
                st.phys_bytes -= 8;
                let lhs_reg = fs_pop_gp(a, st, is64);
                waot::x64_imul_rr(a, is64, lhs_reg, waot::R10);
                fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: lhs_reg, .. });
            } else {
                let lhs_reg = fs_pop_gp(a, st, is64);
                if rhs.kind == FV_IMM && fs_fits_i32(rhs.imm, is64) {
                    waot::x64_imul_rri(a, is64, lhs_reg, lhs_reg, rhs.imm as! i32);
                } else if rhs.kind == FV_REG {
                    waot::x64_imul_rr(a, is64, lhs_reg, rhs.reg);
                    st.reg_mask &= ~fs_reg_bit(rhs.reg);
                } else {
                    if rhs.kind == FV_LOCAL { waot::x64_mov_rm(a, is64, waot::R10, waot::RBP, st.loc_disp[rhs.loc]); }
                    else { waot::x64_mov_ri64(a, waot::R10, rhs.imm); }
                    waot::x64_imul_rr(a, is64, lhs_reg, waot::R10);
                }
                fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: lhs_reg, .. });
            }
        } else if op == 0x6d || op == 0x7f { fs_emit_div_rem(a, st, op == 0x7f, true, false, traps); }
        else if op == 0x6e || op == 0x80 { fs_emit_div_rem(a, st, op == 0x80, false, false, traps); }
        else if op == 0x6f || op == 0x81 { fs_emit_div_rem(a, st, op == 0x81, true, true, traps); }
        else if op == 0x70 || op == 0x82 { fs_emit_div_rem(a, st, op == 0x82, false, true, traps); }
        else if op == 0x74 || op == 0x86 { fs_emit_shift(a, st, op == 0x86, 4); } // shl
        else if op == 0x75 || op == 0x87 { fs_emit_shift(a, st, op == 0x87, 7); } // shr_s
        else if op == 0x76 || op == 0x88 { fs_emit_shift(a, st, op == 0x88, 5); } // shr_u
        else if op == 0x77 || op == 0x89 { fs_emit_shift(a, st, op == 0x89, 0); } // rotl
        else if op == 0x78 || op == 0x8a { fs_emit_shift(a, st, op == 0x8a, 1); } // rotr
        else if op == 0x67 || op == 0x68 || op == 0x79 || op == 0x7a { // clz / ctz
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op >= 0x79;
            let leading = op == 0x67 || op == 0x79;
            let r = fs_pop_gp(a, st, is64);
            waot::x64_count_zeros(a, is64, leading, r, waot::R10);
            fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: r, .. });
        } else if op == 0x69 || op == 0x7b { // popcnt
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op == 0x7b;
            let r = fs_pop_gp(a, st, is64);
            a.code.push(0xf3);
            waot::x64_rex(a, is64, r, 0, r);
            a.code.push(0x0f); a.code.push(0xb8);
            a.code.push(0xc0 | ((r & 7) << 3) | (r & 7));
            fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: r, .. });
        } else if op == 0x8b || op == 0x8c || op == 0x99 || op == 0x9a { // f32/f64 abs / neg
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op >= 0x99;
            let is_neg = op == 0x8c || op == 0x9a;
            let x = fs_pop_xmm(a, st, is64, false);
            if is64 {
                waot::x64_mov_ri64(a, waot::R10, if is_neg { 0x8000000000000000 } else { 0x7fffffffffffffff });
                waot::x64_movq_xmm_gpr(a, 7, waot::R10);
                waot::x64_sse_op(a, 0x66, if is_neg { 0x57 } else { 0x54 }, x, 7);
            } else {
                waot::x64_mov_ri32(a, waot::R10, if is_neg { 0x80000000 } else { 0x7fffffff });
                waot::x64_movd_xmm_gpr(a, 7, waot::R10);
                waot::x64_sse_op(a, 0, if is_neg { 0x57 } else { 0x54 }, x, 7);
            }
            fs_push_val(st, FastVal { kind: FV_XMM, is64: is64, reg: x, .. });
        } else if op == 0x91 || op == 0x9f { // sqrt
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op == 0x9f;
            let x = fs_pop_xmm(a, st, is64, false);
            waot::x64_sse_op(a, if is64 { 0xf2 } else { 0xf3 }, 0x51, x, x);
            fs_push_val(st, FastVal { kind: FV_XMM, is64: is64, reg: x, .. });
        } else if (op >= 0x92 && op <= 0x95) || (op >= 0xa0 && op <= 0xa3) { // f32/f64 add/sub/mul/div
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op >= 0xa0;
            let k = if is64 { op - 0xa0 } else { op - 0x92 };
            let sse_ops: u8[4] = [0x58, 0x5c, 0x59, 0x5e];
            let rhs = fs_pop_xmm(a, st, is64, false);
            let lhs = fs_pop_xmm(a, st, is64, false);
            waot::x64_sse_op(a, if is64 { 0xf2 } else { 0xf3 }, sse_ops[k], lhs, rhs);
            st.xmm_mask &= ~fs_reg_bit(rhs);
            fs_push_val(st, FastVal { kind: FV_XMM, is64: is64, reg: lhs, .. });
        } else if op == 0xa7 { // i32.wrap_i64
            if st.has_cmp { fs_mat_cmp(a, st); }
            let r = fs_pop_gp(a, st, false);
            waot::x64_mov_rr(a, false, r, r);
            fs_push_val(st, FastVal { kind: FV_REG, is64: false, reg: r, .. });
        } else if op == 0xac { // i64.extend_i32_s
            if st.has_cmp { fs_mat_cmp(a, st); }
            let r = fs_pop_gp(a, st, false);
            waot::x64_movsx_r32(a, r, r);
            fs_push_val(st, FastVal { kind: FV_REG, is64: true, reg: r, .. });
        } else if op == 0xad { // i64.extend_i32_u
            if st.has_cmp { fs_mat_cmp(a, st); }
            let r = fs_pop_gp(a, st, false);
            waot::x64_mov_rr(a, false, r, r);
            fs_push_val(st, FastVal { kind: FV_REG, is64: true, reg: r, .. });
        } else if op == 0xb2 || op == 0xb4 || op == 0xb7 || op == 0xb9 { // f32/f64.convert_i32/i64_s
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is_f64 = op >= 0xb7;
            let src64 = op == 0xb4 || op == 0xb9;
            let r = fs_pop_gp(a, st, src64);
            let x = fs_alloc_xmm(a, st);
            waot::x64_cvtsi2fp(a, src64, is_f64, x, r);
            st.reg_mask &= ~fs_reg_bit(r);
            fs_push_val(st, FastVal { kind: FV_XMM, is64: is_f64, reg: x, .. });
        } else if op == 0xb3 || op == 0xb8 { // f32/f64.convert_i32_u
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is_f64 = op == 0xb8;
            let r = fs_pop_gp(a, st, false);
            waot::x64_mov_rr(a, false, r, r); // zero-extend to 64-bit
            let x = fs_alloc_xmm(a, st);
            waot::x64_cvtsi2fp(a, true, is_f64, x, r);
            st.reg_mask &= ~fs_reg_bit(r);
            fs_push_val(st, FastVal { kind: FV_XMM, is64: is_f64, reg: x, .. });
        } else if op == 0xb5 || op == 0xba { // f32/f64.convert_i64_u
            fs_emit_fp_convert_u64(a, st, op == 0xba);
        } else if op == 0xb6 { // f32.demote_f64
            if st.has_cmp { fs_mat_cmp(a, st); }
            let x = fs_pop_xmm(a, st, true, false);
            waot::x64_sse_op(a, 0xf2, 0x5a, x, x); // cvtsd2ss
            fs_push_val(st, FastVal { kind: FV_XMM, is64: false, reg: x, .. });
        } else if op == 0xbb { // f64.promote_f32
            if st.has_cmp { fs_mat_cmp(a, st); }
            let x = fs_pop_xmm(a, st, false, false);
            waot::x64_sse_op(a, 0xf3, 0x5a, x, x); // cvtss2sd
            fs_push_val(st, FastVal { kind: FV_XMM, is64: true, reg: x, .. });
        } else if op == 0xbc || op == 0xbd { // i32/i64.reinterpret_f32/f64
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op == 0xbd;
            let x = fs_pop_xmm(a, st, is64, false);
            let r = fs_alloc_reg(a, st);
            if is64 { waot::x64_movq_gpr_xmm(a, r, x); } else { waot::x64_movd_gpr_xmm(a, r, x); }
            st.xmm_mask &= ~fs_reg_bit(x);
            fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: r, .. });
        } else if op == 0xbe || op == 0xbf { // f32/f64.reinterpret_i32/i64
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op == 0xbf;
            let r = fs_pop_gp(a, st, is64);
            let x = fs_alloc_xmm(a, st);
            if is64 { waot::x64_movq_xmm_gpr(a, x, r); } else { waot::x64_movd_xmm_gpr(a, x, r); }
            st.reg_mask &= ~fs_reg_bit(r);
            fs_push_val(st, FastVal { kind: FV_XMM, is64: is64, reg: x, .. });
        } else if op == 0xc0 || op == 0xc1 || op == 0xc2 || op == 0xc3 || op == 0xc4 { // sign-extend
            if st.has_cmp { fs_mat_cmp(a, st); }
            let is64 = op >= 0xc2;
            let r = fs_pop_gp(a, st, is64);
            if op == 0xc0 || op == 0xc2 { waot::x64_movsx_r8(a, is64, r, r); }
            else if op == 0xc1 || op == 0xc3 { waot::x64_movsx_r16(a, is64, r, r); }
            else { waot::x64_movsx_r32(a, r, r); }
            fs_push_val(st, FastVal { kind: FV_REG, is64: is64, reg: r, .. });
        } else if op == 0xfc {
            if st.has_cmp { fs_mat_cmp(a, st); }
            let sub = fs_uleb32(raw, pos);
            if sub == 10 { // memory.copy
                let dst_m = fs_uleb32(raw, pos);
                let src_m = fs_uleb32(raw, pos);
                if dst_m != 0 || src_m != 0 || memcpy_lbl < 0 { return false; }
                fs_flush_all(a, st);
                fs_pop_into(a, st, waot::RCX, wide);
                fs_pop_into(a, st, waot::R11, wide);
                fs_pop_into(a, st, waot::RDI, wide);
                memcpy_used = true;
                waot::x64_call(a, memcpy_lbl);
            } else if sub == 11 { // memory.fill
                let mem = fs_uleb32(raw, pos);
                if mem != 0 { return false; }
                fs_flush_all(a, st);
                fs_pop_into(a, st, waot::RCX, wide);
                fs_pop_into(a, st, waot::RAX, false);
                fs_pop_into(a, st, waot::RDI, wide);
                waot::x64_mov_rr(a, true, waot::R10, waot::RDI);
                waot::x64_add_rr(a, true, waot::R10, waot::RCX);
                waot::x64_jcc(a, waot::CC_B, traps.bounds);
                waot::x64_cmp_rr(a, true, waot::R10, waot::R13);
                waot::x64_jcc(a, waot::CC_A, traps.bounds);
                waot::x64_add_rr(a, true, waot::RDI, waot::R12);
                a.code.append("\xf3\xaa"); // rep stosb
            } else {
                return false;
            }
        } else if op == 0xfd {
            if st.has_cmp { fs_mat_cmp(a, st); }
            let sub = fs_uleb32(raw, pos);
            if sub == 0 { // v128.load
                let off, mem = fs_memarg(raw, pos, wide);
                if mem != 0 { return false; }
                let disp = fs_emit_mem_addr(a, st, wide, off, 16, traps.bounds);
                let x = fs_alloc_xmm(a, st);
                waot::x64_movdqu_idx_d(a, x, waot::R12, waot::R10, disp);
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else if sub == 11 { // v128.store
                let off, mem = fs_memarg(raw, pos, wide);
                if mem != 0 { return false; }
                let x = fs_pop_xmm(a, st, false, true);
                let disp = fs_emit_mem_addr(a, st, wide, off, 16, traps.bounds);
                waot::x64_movdqu_store_idx_d(a, waot::R12, waot::R10, x, disp);
                st.xmm_mask &= ~fs_reg_bit(x);
            } else if sub == 12 { // v128.const
                let ro_off = waot::x64_add_rodata(a, raw[pos..pos + 16]);
                pos += 16;
                let x = fs_alloc_xmm(a, st);
                waot::x64_movdqu_rip(a, x, ro_off);
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else if sub == 0x0f { // i8x16.splat
                let r = fs_pop_gp(a, st, false);
                let x = fs_alloc_xmm(a, st);
                waot::x64_movd_xmm_gpr(a, x, r);
                st.reg_mask &= ~fs_reg_bit(r);
                waot::x64_sse_op(a, 0x66, 0xef, 7, 7); // pxor xmm7, xmm7
                waot::x64_sse38_op(a, 0x00, x, 7);     // pshufb x, xmm7
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else if sub == 0x12 { // i64x2.splat
                let r = fs_pop_gp(a, st, true);
                let x = fs_alloc_xmm(a, st);
                waot::x64_movq_xmm_gpr(a, x, r);
                st.reg_mask &= ~fs_reg_bit(r);
                waot::x64_sse_op(a, 0x66, 0x6c, x, x); // punpcklqdq x, x
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else if sub == 0x1d { // i64x2.extract_lane
                let lane = raw[pos];
                pos += 1;
                let x = fs_pop_xmm(a, st, false, true);
                if lane == 1 { waot::x64_sse_op(a, 0x66, 0x6d, x, x); } // punpckhqdq x, x
                let r = fs_alloc_reg(a, st);
                waot::x64_movq_gpr_xmm(a, r, x);
                st.xmm_mask &= ~fs_reg_bit(x);
                fs_push_val(st, FastVal { kind: FV_REG, is64: true, reg: r, .. });
            } else if sub == 0x1e { // i64x2.replace_lane
                let lane = raw[pos];
                pos += 1;
                let r = fs_pop_gp(a, st, true);
                let x = fs_pop_xmm(a, st, false, true);
                fs_pinsrq(a, x, r, lane);
                st.reg_mask &= ~fs_reg_bit(r);
                fs_push_val(st, FastVal { kind: FV_XMM, is_v128: true, reg: x, .. });
            } else {
                return false;
            }
        } else {
            return false;
        }
    }

    // Epilogue: Store ABI 5 stack return (matches x64_codegen.goose:3085-3120).
    waot::x64_bind(a, epilogue_lbl);
    if res_slots <= 1 {
        if res_slots == 1 { waot::x64_pop(a, waot::RAX); }
        a.code.push(0xc9); // leave
        waot::host_return(a, arg_bytes / 8, res_slots == 1, false);
    } else {
        waot::x64_mov_rm(a, true, waot::R11, waot::RBP, 8);
        waot::x64_mov_rm(a, true, waot::RCX, waot::RBP, 0);
        let dest = 16 + arg_bytes - res_bytes;
        for i in 0..res_slots {
            let off = ((res_slots - 1 - i) * 8) as i32;
            waot::x64_mov_rm(a, true, waot::RAX, waot::RSP, off);
            waot::x64_mov_mr(a, true, waot::RBP, dest + off, waot::RAX);
        }
        waot::x64_mov_rr(a, true, waot::RSP, waot::RBP);
        waot::x64_add_ri(a, true, waot::RSP, dest);
        waot::x64_mov_rr(a, true, waot::RBP, waot::RCX);
        waot::x64_push(a, waot::R11);
        waot::x64_ret(a);
    }
    return true;
}

// Parallel worker for wtime-goose: streaming validate + 1-pass fast Store emit (with per-body fallback).
// Input layout: raw || live(nb) || owner(nb*4) || vectors(ng*4) || meta_len(4).
fn fast_store_worker(slot: i64, total_slots: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    out.clear();
    if input.len < 8 { out.push(0); return true; }
    let meta_len = binary::u32le(input, input.len - 4) as i64;
    if meta_len < 0 || meta_len + 4 > input.len { out.push(0); return true; }
    let split = input.len - 4 - meta_len;
    let raw = input[..split];
    let meta = input[split..input.len - 4];
    let feats = wtype::features_all_phase3_core();
    var lims = wtype::limits_default();
    lims.max_call_depth = 4000000;
    lims.max_stack_height = 64000000;
    lims.max_memory_pages = 1048576;
    lims.max_memory_bytes = 68719476736;
    lims.max_store_memory_bytes = 68719476736;
    lims.max_instructions = 1073741824;
    lims.max_module_bytes = 268435456;
    var m = wdec::Module {};
    let ed = wdec::decode_module_opt(raw, feats, lims, m, true);
    if !wtype::err_is_ok(ed) { out.push(0); return true; }
    let nb = m.bodies.len;
    let ng = m.globals.len;
    if meta.len != nb + nb * 4 + ng * 4 { out.push(0); return true; }
    let live = meta[0..nb];
    var owner: i32[>..] = [];
    owner.resize(nb, 0);
    for bi in 0..nb { owner[bi] = binary::u32le(meta, nb + bi * 4) as! i32; }
    var vectors: u32[>..] = [];
    vectors.resize(ng, 0);
    for gi in 0..ng { vectors[gi] = binary::u32le(meta, nb + nb * 4 + gi * 4); }

    let total_funcs = wdec::mod_total_funcs(m);
    var local_a = waot::X64Asm { streaming: true, baseline: true, .. };
    local_a.relax_store = false;
    // Shared symbol IDs:
    //   0..total_funcs-1: func_lbls
    //   total_funcs + 0..7: traps (bounds, overflow, divide, table_bounds, bad_call, unreachable, invalid_conversion, unaligned)
    //   total_funcs + 8: stack_trap
    //   total_funcs + 9: done
    //   total_funcs + 10: memcpy_lbl
    //   total_funcs + 11: grow_helper
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs { func_lbls.push(waot::x64_new_label(local_a)); }
    let traps = waot::X64Traps {
        bounds: waot::x64_new_label(local_a),
        overflow: waot::x64_new_label(local_a),
        divide: waot::x64_new_label(local_a),
        table_bounds: waot::x64_new_label(local_a),
        bad_call: waot::x64_new_label(local_a),
        unreachable: waot::x64_new_label(local_a),
        invalid_conversion: waot::x64_new_label(local_a),
        unaligned: waot::x64_new_label(local_a),
    };
    let stack_trap = waot::x64_new_label(local_a);
    let done_lbl = waot::x64_new_label(local_a);
    let memcpy_lbl = waot::x64_new_label(local_a);
    local_a.grow_helper = waot::x64_new_label(local_a);
    var memcpy_used = false;

    var ctx = wval::FastValCtx {};
    wval::sv_init_tables(m, ctx);
    ctx.vstack.resize(2048, 0);
    var fst = FastState {};
    var chunk_locals: i64 = 0;
    var chunk_insns: i64 = 0;
    var saw_loop = false;
    var body_ids: u32[>..] = [];
    var body_offs: u32[>..] = [];
    var pgo = waot::Pgo {};
    var dispatch: i64[>..] = [];
    var segments: i64[>..] = [];
    segments.resize(m.elements.len + m.data.len, 0);
    var all_cold_stubs = waot::ColdStubPool {
        allow_traps: false,
        traps_unreachable: -1,
        memcpy_lbl: memcpy_lbl,
        ..
    };
    let mod_locs = m.local_types.len;
    let mod_insns = m.insns.len;
    let mod_offs = m.insn_offsets.len;
    let mod_u32 = m.u32_pool.len;

    for bi in 0..nb {
        if (owner[bi] as i64) != slot { continue; }
        m.saw_data_count_op = false;
        let loc0 = chunk_locals;
        let status = wval::sv_validate_body(raw, m, feats, lims, bi, ctx, chunk_locals, chunk_insns);
        if status != wval::SV_OK || ctx.saw_tail || m.saw_data_count_op {
            out.push(0);
            return true;
        }
        let nparams = m.subtypes[m.functions[bi]].len1;
        if nparams + (chunk_locals - loc0) > lims.max_locals {
            out.push(0);
            return true;
        }
        m.bodies[bi].needs_stack_restore = ctx.needs_stack_restore;
        m.bodies[bi].has_deep_return = ctx.has_deep_return;
        m.bodies[bi].maximum_nesting = ctx.maximum_nesting;
        m.bodies[bi].stack_peak = ctx.stack_peak;
        if live[bi] == 0 { continue; }

        let c0 = local_a.code.len;
        let r0 = local_a.rodata.len;
        let f0 = local_a.fixups.len;
        let l0 = local_a.labels.len;
        let fidx = (m.imported_funcs as i64) + bi;
        let saved_lbl = local_a.labels[func_lbls[fidx]];
        var fast_ok = fast_store_body(local_a, fst, raw, m, bi, func_lbls, traps, vectors, stack_trap, memcpy_lbl, memcpy_used);
        if !fast_ok {
            // Reset and compile this single body via decoded baseline x64_compile_func.
            local_a.code.resize(c0, 0);
            local_a.rodata.resize(r0, 0);
            local_a.fixups.resize(f0, waot::X64Fixup {});
            local_a.labels.resize(l0, -1);
            local_a.labels[func_lbls[fidx]] = saved_lbl;
            m.local_types.resize(mod_locs, wtype::ValType {});
            m.insns.resize(mod_insns, wdec::Instruction {});
            m.insn_offsets.resize(mod_offs, 0);
            m.u32_pool.resize(mod_u32, 0);
            m.catches.clear();
            m.resume_handlers.clear();
            m.budget = wdec::DecodeBudget {};
            m.saw_gc_op = false;
            m.saw_cont_op = false;
            m.saw_host_tail = false;
            // Marks the 16-byte drops and selects, which a plain decode leaves out.
            var again_locals: i64 = 0;
            var again_insns: i64 = 0;
            let decoded = wval::sv_validate_and_decode_body(raw, m, feats, lims, bi, ctx, again_locals, again_insns);
            if decoded != wval::SV_OK || m.saw_gc_op || m.saw_cont_op || m.saw_host_tail {
                out.push(0);
                return true;
            }
            for k in m.bodies[bi].insns_start..m.bodies[bi].insns_start + m.bodies[bi].insns_len {
                let mop = m.insns[k].opcode;
                if mop >= 0xfe00 || (mop & 0xff00) == 0xfa00 { out.push(0); return true; }
                if mop == 0x03 { saw_loop = true; }
            }
            let ce = waot::x64_compile_func(local_a, m, bi, func_lbls, traps, false, dispatch, &pgo, vectors,
                stack_trap, -1, [], false, done_lbl, [], segments, 0, traps.bounds, [], false, -1, false, [], true, &all_cold_stubs);
            if !wtype::err_is_ok(ce) { out.push(0); return true; }
            if all_cold_stubs.memcpy_used { memcpy_used = true; }
        }
        body_ids.push(bi as u32);
        body_offs.push(local_a.labels[func_lbls[fidx]] as u32);
    }

    // Emit local trap stubs, memcpy, and grow helpers inside this worker so 99%
    // of fixups (every bounds/div/stack/memcpy check) resolve locally in parallel!
    if memcpy_used {
        let wide = m.memories[0].index_type == wtype::IndexType.I64;
        waot::vs_emit_fast_memcpy_helper(local_a, memcpy_lbl, traps.bounds, wide);
    }
    if local_a.grow_used {
        waot::x64_bind(local_a, local_a.grow_helper);
        waot::store_grow_body(local_a, 0);
        waot::x64_ret(local_a);
    }
    let lfaults: i64[9] = [traps.unreachable, traps.bounds, traps.table_bounds, traps.bad_call, traps.divide, traps.overflow, traps.invalid_conversion, stack_trap, traps.unaligned];
    let lcodes: u32[9] = [1, 2, 3, 4, 5, 6, 7, 8, 13];
    for lbl, i in lfaults {
        waot::x64_bind(local_a, lbl);
        waot::x64_mov_ri32(local_a, waot::R11, lcodes[i]);
        waot::x64_jmp(local_a, done_lbl);
    }

    var ext_pos: u32[>..] = [];
    var ext_sym: u32[>..] = [];
    var ext_kind: u32[>..] = [];
    for fx in local_a.fixups {
        if fx.kind == 0 {
            let target_off = local_a.labels[fx.label];
            if target_off >= 0 {
                waot::x64_patch_i32_at(local_a.code, fx.pos, (target_off - (fx.pos + 4)) as! i32);
            } else {
                ext_pos.push(fx.pos as u32);
                ext_sym.push(fx.label as u32);
                ext_kind.push(0);
            }
        } else if fx.kind == 2 {
            ext_pos.push(fx.pos as u32);
            ext_sym.push(fx.label as u32);
            ext_kind.push(2);
        } else {
            out.push(0);
            return true;
        }
    }

    out.push(1);
    binary::write_u64le(out, chunk_locals as u64);
    binary::write_u64le(out, chunk_insns as u64);
    let fl: u32 = if saw_loop { 4 } else { 0 };
    binary::write_u32le(out, fl);
    binary::write_u32le(out, body_ids.len as u32);
    binary::write_u32le(out, local_a.code.len as u32);
    binary::write_u32le(out, local_a.rodata.len as u32);
    binary::write_u32le(out, ext_pos.len as u32);
    for i in 0..body_ids.len {
        binary::write_u32le(out, body_ids[i]);
        binary::write_u32le(out, body_offs[i]);
    }
    for i in 0..ext_pos.len {
        binary::write_u32le(out, ext_pos[i]);
        binary::write_u32le(out, ext_sym[i]);
        binary::write_u32le(out, ext_kind[i]);
    }
    out.append(local_a.code);
    out.append(local_a.rodata);
    return true;
}

// Compile an eligible single-use Goose module directly into [rodata | 4K pad | code]
// + StoreMeta + StoreCode offsets (zero ELF headers, zero full decode_module).
// Returns (ok, rx, end, entry_off, image_buf, meta_bytes, code_offs).
fn fast_store_compile(
    raw: const u8[:],
    m: wdec::Module&,
    lims: const wtype::ResourceLimits&,
    canon_ids: const u32[:],
    canon_count: u32,
    buf_out: u8[>..]&,
    rx_out: i64&,
    end_out: i64&,
    entry_out: i64&,
    meta_bytes_out: u8[>..]&,
    first_off: i64&,
    last_off: i64&,
    init_off: i64&,
    def_offs: i64[>..]&,
    host_offs: i64[>..]&,
    export_offs: i64[>..]&,
) -> bool {
    if m.bytes.len == 0 { m.bytes.append(raw); }
    if m.has_start || m.memories.len != 1 || m.imported_memories != 0 || m.memories[0].shared
        || m.memories[0].page_size_log2 != 16 || !m.memories[0].limits.has_max
        || m.memories[0].limits.min > 65536 || m.tags.len != 0 || m.imported_tags != 0
        || m.imported_globals != 0 || m.imported_tables != 0 {
        return false;
    }
    for imp in m.imports {
        let nm = wdec::mod_slice(m, imp.module_span);
        if imp.kind != wdec::ImportKindTag.Func || (nm != "goose" && nm != "env") { return false; }
    }
    for el in m.elements {
        if el.mode == wdec::SegmentModeKind.Passive { return false; }
    }
    for d in m.data {
        if d.mode == wdec::SegmentModeKind.Passive { return false; }
    }
    var has_start = false;
    var has_mem = false;
    for ex in m.exports {
        let nm = wdec::mod_slice(m, ex.name);
        if nm == "__set_stack_limits" { return false; }
        if nm == "memory" && ex.kind == wtype::ExternalKind.Memory { has_mem = true; }
        if nm == "_start" && ex.kind == wtype::ExternalKind.Func && ex.index >= m.imported_funcs {
            let ty = m.subtypes[m.functions[ex.index - m.imported_funcs]];
            has_start = ty.len1 == 0 && ty.len2 == 0;
        }
    }
    if !has_start || !has_mem { return false; }

    var plan = waot::StorePlan { canon_count: canon_count, no_table_grow: true, .. };
    plan.slots.append(canon_ids);
    if !waot::encode_store_metadata(m, plan, meta_bytes_out, false) { return false; }
    if plan.gc || plan.continuations || plan.exceptions || plan.threads { return false; }

    let nb = m.bodies.len;
    var avail = wtype::map_available();
    var lanes: i64 = 1;
    if raw.len >= 262144 && nb >= 64 && avail >= 2 {
        lanes = raw.len / 262144;
        if lanes < 2 { lanes = 2; }
        let cap = if avail > 8 { 8 } else { avail };
        if lanes > cap { lanes = cap; }
        if lanes > nb { lanes = nb; }
    }
    var live: u8[>..] = [];
    if lanes == 1 && nb >= 32 {
        waot::x64_compute_live_raw(raw, m, live);
    } else {
        live.resize(nb, 1);
    }

    // Assemble final Store image directly into `a` (rodata + code).
    var a = waot::X64Asm { streaming: true, baseline: true, .. };
    a.relax_store = false;
    let total_funcs = wdec::mod_total_funcs(m);
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs { func_lbls.push(waot::x64_new_label(a)); }
    let traps = waot::X64Traps {
        bounds: waot::x64_new_label(a),
        overflow: waot::x64_new_label(a),
        divide: waot::x64_new_label(a),
        table_bounds: waot::x64_new_label(a),
        bad_call: waot::x64_new_label(a),
        unreachable: waot::x64_new_label(a),
        invalid_conversion: waot::x64_new_label(a),
        unaligned: waot::x64_new_label(a),
    };
    let stack_trap = waot::x64_new_label(a);
    let done_lbl = waot::x64_new_label(a);
    let memcpy_lbl = waot::x64_new_label(a);
    a.grow_helper = waot::x64_new_label(a);
    let init_done = waot::x64_new_label(a);
    let first_lbl = waot::x64_new_label(a);
    let end_lbl = waot::x64_new_label(a);
    let init_lbl = waot::x64_new_label(a);
    let dummy_ret = waot::x64_new_label(a);

    var segments: i64[>..] = [];
    if !waot::store_segments(a, m, segments, plan) { return false; }

    waot::x64_bind(a, first_lbl);
    var memcpy_used = false;
    var grow_used = false;

    if lanes == 1 {
        // Zero-copy single-lane path: validate + emit directly into `a` without re-decoding or IPC.
        let feats = wtype::features_all_phase3_core();
        var ctx = wval::FastValCtx {};
        wval::sv_init_tables(m, ctx);
        ctx.vstack.resize(2048, 0);
        var fst = FastState {};
        var total_locals: i64 = 0;
        var total_insns: i64 = 0;
        var pgo = waot::Pgo {};
        var dispatch: i64[>..] = [];
        var all_cold_stubs = waot::ColdStubPool {
            allow_traps: false,
            traps_unreachable: -1,
            memcpy_lbl: memcpy_lbl,
            ..
        };
        var vectors: u32[>..] = [];
        vectors.resize(m.globals.len, 0);
        for gi in 0..m.globals.len {
            if gi < plan.vectors.len { vectors[gi] = plan.vectors[gi]; }
        }
        let mod_locs = m.local_types.len;
        let mod_insns = m.insns.len;
        let mod_offs = m.insn_offsets.len;
        let mod_u32 = m.u32_pool.len;
        for bi in 0..nb {
            m.saw_data_count_op = false;
            let loc0 = total_locals;
            let status = wval::sv_validate_body(raw, m, feats, lims, bi, ctx, total_locals, total_insns);
            if status != wval::SV_OK || ctx.saw_tail || m.saw_data_count_op { return false; }
            let nparams = m.subtypes[m.functions[bi]].len1;
            if nparams + (total_locals - loc0) > lims.max_locals { return false; }
            if total_locals > lims.max_total_locals || total_insns > lims.max_instructions { return false; }
            m.bodies[bi].needs_stack_restore = ctx.needs_stack_restore;
            m.bodies[bi].has_deep_return = ctx.has_deep_return;
            m.bodies[bi].maximum_nesting = ctx.maximum_nesting;
            m.bodies[bi].stack_peak = ctx.stack_peak;
            if live[bi] == 0 { continue; }
            let c0 = a.code.len;
            let r0 = a.rodata.len;
            let f0 = a.fixups.len;
            let l0 = a.labels.len;
            let fidx = (m.imported_funcs as i64) + bi;
            let saved_lbl = a.labels[func_lbls[fidx]];
            let fast_ok = fast_store_body(a, fst, raw, m, bi, func_lbls, traps, vectors, stack_trap, memcpy_lbl, memcpy_used);
            if !fast_ok {
                a.code.resize(c0, 0);
                a.rodata.resize(r0, 0);
                a.fixups.resize(f0, waot::X64Fixup {});
                a.labels.resize(l0, -1);
                a.labels[func_lbls[fidx]] = saved_lbl;
                m.local_types.resize(mod_locs, wtype::ValType {});
                m.insns.resize(mod_insns, wdec::Instruction {});
                m.insn_offsets.resize(mod_offs, 0);
                m.u32_pool.resize(mod_u32, 0);
                m.catches.clear();
                m.resume_handlers.clear();
                m.budget = wdec::DecodeBudget {};
                m.saw_gc_op = false;
                m.saw_cont_op = false;
                m.saw_host_tail = false;
                // Marks the 16-byte drops and selects, which a plain decode leaves out.
                var again_locals: i64 = 0;
                var again_insns: i64 = 0;
                let decoded = wval::sv_validate_and_decode_body(raw, m, feats, lims, bi, ctx, again_locals, again_insns);
                if decoded != wval::SV_OK || m.saw_gc_op || m.saw_cont_op || m.saw_host_tail { return false; }
                for k in m.bodies[bi].insns_start..m.bodies[bi].insns_start + m.bodies[bi].insns_len {
                    let mop = m.insns[k].opcode;
                    if mop >= 0xfe00 || (mop & 0xff00) == 0xfa00 { return false; }
                }
                let ce = waot::x64_compile_func(a, m, bi, func_lbls, traps, false, dispatch, &pgo, vectors,
                    stack_trap, -1, [], false, done_lbl, [], segments, 0, traps.bounds, [], false, -1, false, [], true, &all_cold_stubs);
                m.local_types.resize(mod_locs, wtype::ValType {});
                m.insns.resize(mod_insns, wdec::Instruction {});
                m.insn_offsets.resize(mod_offs, 0);
                m.u32_pool.resize(mod_u32, 0);
                if !wtype::err_is_ok(ce) { return false; }
                if all_cold_stubs.memcpy_used { memcpy_used = true; }
            }
        }
        grow_used = a.grow_used;
    } else {
        var owner: i32[>..] = [];
        waot::x64_contiguous_assign(m, lanes, owner, live);

        // Build shared worker input: raw || live || owner || vectors || meta_len.
        var work_in: u8[>..] = [];
        work_in.append(raw);
        let mstart = work_in.len;
        work_in.append(live);
        for o in owner { binary::write_u32le(work_in, o as! u32); }
        for gi in 0..m.globals.len {
            let v = if gi < plan.vectors.len { plan.vectors[gi] } else { 0 };
            binary::write_u32le(work_in, v);
        }
        binary::write_u32le(work_in, (work_in.len - mstart) as u32);

        var workers: i64[>..] = [];
        let handle = wtype::spawn_blob_workers(work_in, 1, lanes, workers);
        if handle <= 0 {
            lanes = 1;
            for bi in 0..nb { owner[bi] = 0; }
            for bi in 0..nb {
                let p = mstart + nb + bi * 4;
                work_in[p] = 0; work_in[p + 1] = 0; work_in[p + 2] = 0; work_in[p + 3] = 0;
            }
        }

        var blob_data: u8[>..] = [];
        var blob_starts: i64[>..] = [];
        var blob_ends: i64[>..] = [];
        let ok0 = fast_store_worker(0, lanes, work_in, 1, blob_data);
        blob_starts.push(0);
        blob_ends.push(blob_data.len);
        var ok_all = ok0 && blob_data.len >= 37 && blob_data[0] == 1;
        if handle > 0 {
            let ok_join = wtype::join_blob_workers(workers);
            ok_all = ok_all && ok_join;
            for slot in 1..lanes {
                if !ok_all { break; }
                let s = blob_data.len;
                let sz = wtype::blob_take(blob_data, handle, slot);
                if sz < 37 || blob_data[s] != 1 { ok_all = false; break; }
                blob_starts.push(s);
                blob_ends.push(blob_data.len);
            }
            let _ = wtype::blob_close(handle);
        }
        if !ok_all { return false; }

        var total_locals: i64 = 0;
        var total_insns: i64 = 0;
        for ci in 0..blob_starts.len {
            let s = blob_starts[ci];
            let e = blob_ends[ci];
            if e - s < 37 || blob_data[s] != 1 { return false; }
            total_locals += binary::u64le(blob_data, s + 1) as! i64;
            total_insns += binary::u64le(blob_data, s + 9) as! i64;
            if total_locals > lims.max_total_locals || total_insns > lims.max_instructions { return false; }
            let n_b = binary::u32le(blob_data, s + 21) as i64;
            let clen = binary::u32le(blob_data, s + 25) as i64;
            let rlen = binary::u32le(blob_data, s + 29) as i64;
            let n_fx = binary::u32le(blob_data, s + 33) as i64;
            var p = s + 37;
            let cbase = a.code.len;
            let rbase = a.rodata.len;
            for _ in 0..n_b {
                let bi = binary::u32le(blob_data, p) as i64;
                let boff = binary::u32le(blob_data, p + 4) as i64;
                p += 8;
                a.labels[func_lbls[(m.imported_funcs as i64) + bi]] = cbase + boff;
            }
            for _ in 0..n_fx {
                let fpos = binary::u32le(blob_data, p) as i64;
                let fsym = binary::u32le(blob_data, p + 4) as i64;
                let fkind = binary::u32le(blob_data, p + 8) as u8;
                p += 12;
                if fkind == 0 {
                    a.fixups.push(waot::X64Fixup { pos: cbase + fpos, label: fsym, kind: 0 });
                } else {
                    a.fixups.push(waot::X64Fixup { pos: cbase + fpos, label: rbase + fsym, kind: 2 });
                }
            }
            if clen > 0 { a.code.append(blob_data[p..p + clen]); p += clen; }
            if rlen > 0 { a.rodata.append(blob_data[p..p + rlen]); }
        }
    }

    // Emit store_definition stubs ONLY for exported functions (and elem-referenced functions).
    var need_def: u8[>..] = [];
    need_def.resize(nb, if m.elements.len > 0 { 1 } else { 0 });
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Func && ex.index >= m.imported_funcs {
            need_def[ex.index - m.imported_funcs] = 1;
        }
    }
    var defs: i64[>..] = [];
    defs.resize(nb, -1);
    for bi in 0..nb {
        let fidx = (m.imported_funcs as i64) + bi;
        if need_def[bi] != 0 && a.labels[func_lbls[fidx]] >= 0 {
            let dl = waot::x64_new_label(a);
            waot::x64_bind(a, dl);
            waot::store_definition(a, m, m.subtypes[m.functions[bi]], func_lbls[fidx], done_lbl, stack_trap);
            defs[bi] = dl;
        }
    }

    if memcpy_used {
        let wide = m.memories[0].index_type == wtype::IndexType.I64;
        waot::vs_emit_fast_memcpy_helper(a, memcpy_lbl, traps.bounds, wide);
    }
    if grow_used {
        waot::x64_bind(a, a.grow_helper);
        waot::store_grow_body(a, 0);
        waot::x64_ret(a);
    }
    for i in 0..m.imported_funcs {
        waot::x64_bind(a, func_lbls[i]);
        waot::store_import(a, m, m.subtypes[plan.func_types[i]], i, done_lbl, -1, stack_trap);
    }
    let faults: i64[9] = [traps.unreachable, traps.bounds, traps.table_bounds, traps.bad_call, traps.divide, traps.overflow, traps.invalid_conversion, stack_trap, traps.unaligned];
    let codes: u32[9] = [1, 2, 3, 4, 5, 6, 7, 8, 13];
    for lbl, i in faults {
        waot::x64_bind(a, lbl);
        waot::x64_mov_ri32(a, waot::R11, codes[i]);
        waot::x64_jmp(a, done_lbl);
    }
    waot::x64_bind(a, done_lbl);
    let ok_done = waot::x64_new_label(a);
    waot::x64_test_rr(a, false, waot::R11, waot::R11);
    waot::x64_jcc(a, waot::CC_E, ok_done);
    waot::x64_mov_rr(a, false, waot::RAX, waot::R11);
    waot::x64_bind(a, ok_done);
    waot::x64_mov_rr(a, true, waot::RSP, waot::RBX);
    waot::store_restore(a);
    let bridge = waot::x64_new_label(a);
    waot::x64_bind(a, end_lbl);
    if plan.signatures.len != 0 { waot::store_callback_bridge(a, bridge); }
    var host_lbls: i64[>..] = [];
    var exp_lbls: i64[>..] = [];
    for id in plan.signatures {
        let h = waot::x64_new_label(a);
        let ex = waot::x64_new_label(a);
        host_lbls.push(h);
        exp_lbls.push(ex);
        waot::x64_bind(a, h);
        waot::store_host_tramp(a, m, m.subtypes[id], bridge);
        waot::x64_bind(a, ex);
        waot::store_export(a, m, m.subtypes[id]);
    }
    waot::x64_bind(a, init_lbl);
    if !waot::store_init(a, m, func_lbls, traps.bounds, init_done, 0, -1, false, traps.table_bounds, traps.bad_call, plan) {
        return false;
    }
    waot::x64_bind(a, dummy_ret);
    waot::x64_ret(a);

    // Pack flat [rodata (padded to >= 4096) | code (padded to 4096)] directly for wt_store_image.
    let rx = if a.rodata.len == 0 { 4096 } else { (a.rodata.len + 4095) & ~4095 };
    for fx in a.fixups {
        if fx.kind == 0 && a.labels[fx.label] < 0 { return false; }
    }
    waot::x64_patch_fixups_pic(a, rx as u64, 0, 0);
    buf_out.clear();
    buf_out.append(a.rodata);
    buf_out.resize(rx, 0);
    buf_out.append(a.code);
    let end = (buf_out.len + 4095) & ~4095;
    buf_out.resize(end, 0);
    rx_out = rx;
    end_out = end;
    entry_out = rx + a.labels[dummy_ret];
    first_off = a.labels[first_lbl];
    last_off = a.labels[end_lbl];
    init_off = a.labels[init_lbl];
    def_offs.clear();
    for bi in 0..nb {
        def_offs.push(if defs[bi] >= 0 { a.labels[defs[bi]] } else { a.labels[traps.bad_call] });
    }
    host_offs.clear();
    for h in host_lbls { host_offs.push(a.labels[h]); }
    export_offs.clear();
    for ex in exp_lbls { export_offs.push(a.labels[ex]); }
    return true;
}
