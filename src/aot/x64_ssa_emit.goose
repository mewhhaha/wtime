namespace waot;

import binary;
import std;
import types.types;
import decode.module;
import validate.subtype;
import aot.x64_asm;
import aot.x64_ssa;
import aot.x64_ssa_sink;
import aot.x64_ssa_views;
import aot.x64_ssa_turns;
import aot.x64_ssa_alloc;
import aot.x64_library;
import aot.x64_tables;
import aot.x64_ssa_simd;
import aot.x64_counts;

// Machine code for x64_ssa.goose.

const SSA_SCRATCH: u8 = 15;  // XMM registers that hold no values
const SSA_SCRATCH2: u8 = 14;
const SSA_TABLES: i64 = 2048; // how many of the last constants are searched for a record

inline fn ssa_is_gpr(l: i64) -> bool { return l >= 0 && l < 16; }
inline fn ssa_is_xmm(l: i64) -> bool { return l >= 16 && l < 32; }
inline fn ssa_is_memory(l: i64) -> bool { return l >= LOC_SLOT; }

fn ssa_offset(s: const Ssa&, l: i64) -> i32 {
    if l >= LOC_BACK { return (l - LOC_BACK + s.ra_back) as! i32; }
    if l >= LOC_OUT - 65536 { return (l - LOC_OUT) as! i32; }
    let off = s.ra_home[l - LOC_SLOT];
    return (if s.bare { off - s.ra_bare_delta } else { off }) as! i32;
}

// ---- Moves ----

recursive fn ssa_put_const(s: const Ssa&, a: X64Asm&, c: i64, to: i64) {
    let x = s.values[c];
    if ssa_is_gpr(to) {
        x64_mov_ri_opt(a, x.imm > 0xFFFFFFFF, to as! u8, x.imm);
        if x.imm == 0 { ssa_zero_known(a, false, to as! u8, CC_NE, true); }
        return;
    }
    if ssa_is_xmm(to) {
        let r = (to - 16) as! u8;
        if x.imm == 0 && (x.ty != ST_V128 || x.b == 0) { x64_sse_op(a, 0, 0x57, r, r); }
        else if x.ty == ST_V128 { x64_movdqu_rip(a, r, x64_add_v128_rodata(a, x.imm, s.wides[x.b])); }
        else if x.ty == ST_F32 { x64_movss_rip(a, r, x64_add_u32_rodata(a, x.imm as! u32)); }
        else { x64_movsd_rip(a, r, x64_add_u64_rodata(a, x.imm)); }
        return;
    }
    let at = ssa_offset(s, to);
    if x.ty == ST_V128 {
        ssa_put_const(s, a, c, 16 + SSA_SCRATCH2 as i64);
        x64_movdqu_mr(a, RSP, at, SSA_SCRATCH2);
    } else if ssa_fits(x.imm as! i64) { x64_mov_mi32(a, true, RSP, at, x.imm as! i32); }
    else {
        x64_mov_mi32(a, false, RSP, at, (x.imm as! u32) as! i32);
        x64_mov_mi32(a, false, RSP, at + 4, ((x.imm >> 32) as! u32) as! i32);
    }
}

fn ssa_move(s: const Ssa&, a: X64Asm&, x: SsaMove) {
    if x.from <= -10 { ssa_put_const(s, a, -10 - x.from, x.to); return; }
    let v = s.values[x.value];
    let wide = !v.zero;
    if v.ty == ST_V128 {
        if ssa_is_xmm(x.from) && ssa_is_xmm(x.to) { x64_sse_op(a, 0, 0x28, (x.to - 16) as! u8, (x.from - 16) as! u8); return; }
        var r = SSA_SCRATCH2;
        if ssa_is_xmm(x.from) { r = (x.from - 16) as! u8; }
        else {
            if ssa_is_xmm(x.to) { r = (x.to - 16) as! u8; }
            x64_movdqu_rm(a, r, RSP, ssa_offset(s, x.from));
        }
        if !ssa_is_xmm(x.to) { x64_movdqu_mr(a, RSP, ssa_offset(s, x.to), r); }
        return;
    }
    if ssa_is_gpr(x.from) {
        let r = x.from as! u8;
        if ssa_is_gpr(x.to) { x64_mov_rr(a, wide, x.to as! u8, r); }
        else if ssa_is_xmm(x.to) { x64_movq_xmm_gpr(a, (x.to - 16) as! u8, r); }
        else { x64_mov_mr(a, true, RSP, ssa_offset(s, x.to), r); } // all of it: a value without upper bits can be read as 64 bits
        return;
    }
    if ssa_is_xmm(x.from) {
        let r = (x.from - 16) as! u8;
        if ssa_is_gpr(x.to) { if v.ty == ST_F32 { x64_movd_gpr_xmm(a, x.to as! u8, r); } else { x64_movq_gpr_xmm(a, x.to as! u8, r); } }
        else if ssa_is_xmm(x.to) { x64_sse_op(a, 0, 0x28, (x.to - 16) as! u8, r); }
        else { x64_movsd_mr(a, RSP, ssa_offset(s, x.to), r); }
        return;
    }
    let from = ssa_offset(s, x.from);
    if ssa_is_gpr(x.to) { x64_mov_rm(a, wide, x.to as! u8, RSP, from); return; }
    let r = if ssa_is_xmm(x.to) { (x.to - 16) as! u8 } else { SSA_SCRATCH2 };
    if wide { x64_movsd_rm(a, r, RSP, from); } else { x64_movss_rm(a, r, RSP, from); }
    if !ssa_is_xmm(x.to) { x64_movsd_mr(a, RSP, ssa_offset(s, x.to), r); }
}

inline fn ssa_same_place(s: const Ssa&, x: i64, y: i64) -> bool {
    if x == y { return true; }
    return ssa_is_memory(x) && ssa_is_memory(y) && ssa_offset(s, x) == ssa_offset(s, y);
}

// A register that holds nothing at a position, or -1. `moves` has the registers of the moves there.
fn ssa_spare(s: const Ssa&, pos: i64, moves: u32, clobber_free: u32 = 0) -> i64 {
    var used = moves;
    for x in s.ra_intervals {
        if x.reg < 0 || x.reg >= 16 || x.start > pos || x.end <= pos { continue; }
        let bit = (1 as u32) << (x.reg as! u32);
        if (clobber_free & bit) != 0 { continue; }
        used |= bit;
    }
    let free = (if s.bare { s.vol } else { s.vol | s.ra_used & s.pres }) & ~used;
    return if free == 0 { -1 } else { ssa_lowest(free) };
}

// Runs the moves of the batch as if at once. At the edge of a block, pos says where that is.
// Tracks both stack offsets (slot) and SSA value IDs (val) currently held in each GPR (or -1).
struct SsaFwd {
    slot: i32[16] = [-1; 16],
    zero: bool[16] = [false; 16],
    slot_wide: bool[16] = [false; 16],
    val: i32[16] = [-1; 16],
    vzero: bool[16] = [false; 16],
    val2: i32[16] = [-1; 16],
    vzero2: bool[16] = [false; 16],
}

fn ssa_fwd_clear(fwd: SsaFwd&) {
    for r in 0..16 { fwd.slot[r] = -1; fwd.zero[r] = false; fwd.slot_wide[r] = false; fwd.val[r] = -1; fwd.val2[r] = -1; }
}

inline fn ssa_fwd_slot_ok(fwd: const SsaFwd&, r: i64, off: i32, wide: bool) -> bool {
    return fwd.slot[r] == off && (if wide { fwd.slot_wide[r] } else { fwd.zero[r] });
}

inline fn ssa_fwd_has(fwd: const SsaFwd&, r: i64, v: i64, wide: bool) -> bool {
    return (fwd.val[r] == v && (wide || fwd.vzero[r])) || (fwd.val2[r] == v && (wide || fwd.vzero2[r]));
}

fn ssa_fwd_set_reg(fwd: SsaFwd&, d: i64, v: i64, vzero: bool) {
    fwd.slot[d] = -1;
    fwd.zero[d] = false;
    fwd.slot_wide[d] = false;
    fwd.val[d] = v as! i32;
    fwd.vzero[d] = vzero;
    fwd.val2[d] = -1;
    fwd.vzero2[d] = false;
}

fn ssa_fwd_loc(s: const Ssa&, fwd: const SsaFwd&, v: i64, pos: i64) -> i64 {
    let l = ssa_loc(s, v, pos);
    if l < LOC_SLOT || l >= LOC_OUT || s.values[v].ty != ST_INT { return l; }
    let off = ssa_offset(s, l);
    let wide = !s.values[v].zero;
    for r in 0..16 {
        if ssa_fwd_slot_ok(fwd, r, off, wide) || ssa_fwd_has(fwd, r, v, wide) {
            return r;
        }
    }
    return l;
}

fn ssa_move_fwd(s: Ssa&, a: X64Asm&, x: SsaMove, fwd: SsaFwd&, spare: i64 = -1) {
    var m = x;
    let v = if m.value >= 0 { s.values[m.value] } else { SsaValue {} };
    let wide = !v.zero;
    if m.from > -10 && m.value >= 0 && ssa_is_memory(m.from) && ssa_is_memory(m.to) && v.ty == ST_INT {
        let from_off = ssa_offset(s, m.from);
        let to_off = ssa_offset(s, m.to);
        var src: i64 = -1;
        for r in 0..16 {
            if ssa_fwd_slot_ok(fwd, r, from_off, wide) || ssa_fwd_has(fwd, r, m.value, wide) { src = r; break; }
        }
        if src >= 0 {
            for r in 0..16 { if fwd.slot[r] == to_off { fwd.slot[r] = -1; fwd.slot_wide[r] = false; } }
            x64_mov_mr(a, true, RSP, to_off, src as! u8);
            return;
        }
        if spare >= 0 {
            s.ra_emit_vol |= (1 as u32) << (spare as! u32);
            x64_mov_rm(a, wide, spare as! u8, RSP, from_off);
            for r in 0..16 { if fwd.slot[r] == to_off { fwd.slot[r] = -1; fwd.slot_wide[r] = false; } }
            x64_mov_mr(a, true, RSP, to_off, spare as! u8);
            fwd.slot[spare] = to_off;
            fwd.zero[spare] = !wide;
            fwd.slot_wide[spare] = true;
            fwd.val[spare] = if m.value >= 0 { m.value as! i32 } else { -1 };
            fwd.vzero[spare] = !wide;
            fwd.val2[spare] = -1;
            fwd.vzero2[spare] = false;
            return;
        }
    }
    if m.from > -10 && ssa_is_gpr(m.from) && ssa_is_gpr(m.to) && m.value >= 0 && v.ty == ST_INT {
        let dst = m.to as i64;
        if ssa_fwd_has(fwd, dst, m.value, wide) {
            return;
        }
    }
    if m.from > -10 && ssa_is_gpr(m.from) && ssa_is_memory(m.to) && m.value >= 0 && v.ty == ST_INT {
        let to_off = ssa_offset(s, m.to);
        if fwd.slot[m.from as i64] == to_off && fwd.slot_wide[m.from as i64] {
            return;
        }
    }
    if m.from > -10 && ssa_is_memory(m.from) && ssa_is_gpr(m.to) && v.ty == ST_INT {
        let off = ssa_offset(s, m.from);
        let dst = m.to as i64;
        if ssa_fwd_slot_ok(fwd, dst, off, wide) || (m.value >= 0 && ssa_fwd_has(fwd, dst, m.value, wide)) {
            return;
        }
        var src: i64 = -1;
        var from_slot = false;
        for r in 0..16 {
            if ssa_fwd_slot_ok(fwd, r, off, wide) {
                src = r;
                from_slot = true;
                if r == dst { break; }
            } else if src < 0 && m.value >= 0 && ssa_fwd_has(fwd, r, m.value, wide) {
                src = r;
            }
        }
        if src >= 0 {
            s.ra_emit_vol |= (1 as u32) << (dst as! u32);
            m.from = src;
            ssa_move(s, a, m);
            let src_z = if from_slot { fwd.zero[src] } else if fwd.val[src] == m.value { fwd.vzero[src] } else { fwd.vzero2[src] };
            let keep_slot = wide || fwd.zero[src];
            fwd.slot[dst] = if from_slot && keep_slot { off } else if keep_slot { fwd.slot[src] } else { -1 };
            fwd.slot_wide[dst] = if keep_slot { fwd.slot_wide[src] } else { false };
            fwd.zero[dst] = !wide || fwd.zero[src];
            fwd.val[dst] = if m.value >= 0 { m.value as! i32 } else { -1 };
            fwd.vzero[dst] = !wide || src_z;
            fwd.val2[dst] = -1;
            fwd.vzero2[dst] = false;
            return;
        }
    }
    if ssa_is_gpr(m.to) { s.ra_emit_vol |= (1 as u32) << (m.to as! u32); }
    else if ssa_is_xmm(m.to) && m.to < LOC_XMM + SSA_XMM_COUNT { s.ra_emit_xmm |= (1 as u16) << ((m.to - LOC_XMM) as! u32); }
    ssa_move(s, a, m);
    if ssa_is_gpr(m.to) {
        let dst = m.to as i64;
        if m.from > -10 && ssa_is_memory(m.from) && v.ty == ST_INT {
            let off = ssa_offset(s, m.from);
            fwd.slot[dst] = off;
            fwd.zero[dst] = !wide;
            fwd.slot_wide[dst] = wide || (m.value >= 0 && v.zero && !ssa_on_stack(s, m.value)
                && (off as i64) >= s.ra_out_bytes && (off as i64) < s.ra_frame);
            fwd.val[dst] = if m.value >= 0 { m.value as! i32 } else { -1 };
            fwd.vzero[dst] = !wide;
            fwd.val2[dst] = -1;
            fwd.vzero2[dst] = false;
        } else if m.from > -10 && ssa_is_gpr(m.from) && v.ty == ST_INT {
            let src = m.from as i64;
            if dst != src {
                let keep_slot = wide || fwd.zero[src];
                fwd.slot[dst] = if keep_slot { fwd.slot[src] } else { -1 };
                fwd.slot_wide[dst] = if keep_slot { fwd.slot_wide[src] } else { false };
                fwd.zero[dst] = !wide || fwd.zero[src];
                let src_has_z = if fwd.val[src] == m.value { fwd.vzero[src] } else if fwd.val2[src] == m.value { fwd.vzero2[src] } else { false };
                if m.value >= 0 {
                    fwd.val[src] = m.value as! i32;
                    fwd.vzero[src] = v.zero || src_has_z;
                }
                fwd.val[dst] = if m.value >= 0 { m.value as! i32 } else { -1 };
                fwd.vzero[dst] = !wide || src_has_z;
                fwd.val2[dst] = -1;
                fwd.vzero2[dst] = false;
            } else {
                if !wide {
                    if !fwd.zero[dst] { fwd.slot[dst] = -1; fwd.slot_wide[dst] = false; }
                    fwd.zero[dst] = true;
                }
                let prev_z = if fwd.val[dst] == m.value { fwd.vzero[dst] } else if fwd.val2[dst] == m.value { fwd.vzero2[dst] } else { false };
                fwd.val[dst] = if m.value >= 0 { m.value as! i32 } else { -1 };
                fwd.vzero[dst] = !wide || prev_z;
                fwd.val2[dst] = -1;
                fwd.vzero2[dst] = false;
            }
        } else {
            fwd.slot[dst] = -1;
            fwd.zero[dst] = false;
            fwd.slot_wide[dst] = false;
            fwd.val[dst] = -1;
            fwd.vzero[dst] = false;
            fwd.val2[dst] = -1;
            fwd.vzero2[dst] = false;
        }
    } else if ssa_is_memory(m.to) {
        let off = ssa_offset(s, m.to);
        for r in 0..16 { if fwd.slot[r] == off { fwd.slot[r] = -1; fwd.slot_wide[r] = false; } }
        if m.from > -10 && ssa_is_gpr(m.from) && v.ty == ST_INT {
            let src = m.from as i64;
            fwd.slot[src] = off;
            fwd.zero[src] = v.zero;
            fwd.slot_wide[src] = true;
            if m.value >= 0 {
                let prev_z = if fwd.val[src] == m.value { fwd.vzero[src] } else if fwd.val2[src] == m.value { fwd.vzero2[src] } else { false };
                fwd.val[src] = m.value as! i32;
                fwd.vzero[src] = v.zero || prev_z;
            }
        }
    }
}

fn ssa_run(s: Ssa&, a: X64Asm&, fwd: SsaFwd&, pos: i64 = -1, clobber_free: u32 = 0, pinned: u32 = 0) {
    // Remember PHI destination mappings (value != result) to publish only AFTER all parallel moves finish.
    var phi_res: i32[32] = [-1; 32];
    var phi_val: i32[32] = [-1; 32];
    var phi_dst: i32[32] = [-1; 32];
    var phi_n: i64 = 0;
    var phi_clear: i32[64] = [-1; 64];
    var phi_cn: i64 = 0;
    var phi_overflow = false;
    for x in s.ra_batch {
        if x.result >= 0 && x.result != x.value {
            if phi_cn < 64 { phi_clear[phi_cn] = x.result as! i32; phi_cn += 1; }
            else { phi_overflow = true; }
            if phi_n < 32 && ssa_is_gpr(x.to) && x.from > -10 && x.value >= 0 && s.values[x.value].ty == ST_INT {
                phi_res[phi_n] = x.result as! i32;
                phi_val[phi_n] = x.value as! i32;
                phi_dst[phi_n] = x.to as! i32;
                phi_n += 1;
            }
        }
    }
    var written: u32 = 0;
    var k: i64 = 0;
    while k < s.ra_batch.len {
        let x = s.ra_batch[k];
        let redundant_reg = x.from > -10 && x.value >= 0 && ssa_is_gpr(x.to)
            && s.values[x.value].ty == ST_INT && ssa_fwd_has(fwd, x.to as i64, x.value, !s.values[x.value].zero);
        let redundant_store = x.from > -10 && x.value >= 0 && ssa_is_gpr(x.from) && ssa_is_memory(x.to)
            && s.values[x.value].ty == ST_INT
            && fwd.slot[x.from as i64] == ssa_offset(s, x.to) && fwd.slot_wide[x.from as i64];
        if ssa_same_place(s, x.from, x.to) || redundant_reg || redundant_store {
            if ssa_is_gpr(x.to) { written |= (1 as u32) << (x.to as! u32); }
            s.ra_batch[k] = s.ra_batch[s.ra_batch.len - 1];
            s.ra_batch.pop();
        } else { k += 1; }
    }
    while s.ra_batch.len > 0 {
        var moved = false;
        // Pass 0: GPR-source moves first (frees source GPRs for later mem->mem copies), preserving fwd.slot.
        // Pass 1: mem->mem moves while destination GPRs of mem/const->GPR moves are still unclaimed.
        // Pass 2: remaining moves preserving fwd.slot.
        // Pass 3: any ready move.
        for pass in 0..4 {
            k = 0;
            while k < s.ra_batch.len {
                let x = s.ra_batch[k];
                let is_mm = x.from > -10 && x.value >= 0 && ssa_is_memory(x.from) && ssa_is_memory(x.to) && s.values[x.value].ty == ST_INT;
                if pass == 0 && (x.from <= -10 || !ssa_is_gpr(x.from)) { k += 1; continue; }
                if pass == 1 && !is_mm { k += 1; continue; }
                var needed = false;
                for y, j in s.ra_batch { if j != k && y.from > -10 && ssa_same_place(s, y.from, x.to) { needed = true; break; } }
                if needed { k += 1; continue; }
                // Constants last: they need no other place.
                if x.from <= -10 && s.ra_batch.len > 1 {
                    var other = false;
                    for y in s.ra_batch { if y.from > -10 { other = true; break; } }
                    if other { k += 1; continue; }
                }
                // Avoid clobbering the last GPR holding a stack slot that another move in the batch reads.
                if pass < 3 && ssa_is_gpr(x.to) && fwd.slot[x.to as i64] >= 0 {
                    let off = fwd.slot[x.to as i64];
                    var dup = false;
                    for r in 0..16 { if r != (x.to as i64) && fwd.slot[r] == off { dup = true; break; } }
                    if !dup {
                        var want_fwd = false;
                        for y, j in s.ra_batch {
                            if j != k && y.from > -10 && ssa_is_memory(y.from) && (ssa_is_gpr(y.to) || ssa_is_memory(y.to)) && y.value >= 0 && s.values[y.value].ty == ST_INT && ssa_offset(s, y.from) == off {
                                want_fwd = true;
                                break;
                            }
                        }
                        if want_fwd { k += 1; continue; }
                    }
                }
                var sp: i64 = -1;
                if pos >= 0 && is_mm {
                    var cur_used: u32 = pinned | written;
                    for y in s.ra_batch {
                        if y.from > -10 && ssa_is_gpr(y.from) { cur_used |= (1 as u32) << (y.from as! u32); }
                    }
                    var fmask: u32 = 0;
                    for r in 0..16 { if fwd.slot[r] >= 0 || fwd.val[r] >= 0 { fmask |= (1 as u32) << (r as! u32); } }
                    sp = ssa_spare(s, pos, cur_used | fmask, clobber_free);
                    if sp < 0 { sp = ssa_spare(s, pos, cur_used, clobber_free); }
                }
                ssa_move_fwd(s, a, x, fwd, sp);
                if ssa_is_gpr(x.to) { written |= (1 as u32) << (x.to as! u32); }
                s.ra_batch[k] = s.ra_batch[s.ra_batch.len - 1];
                s.ra_batch.pop();
                moved = true;
            }
            if moved || s.ra_batch.len == 0 { break; }
        }
        if moved || s.ra_batch.len == 0 { continue; }
        // Only cycles are left, and moves of constants.
        k = 0;
        while s.ra_batch[k].from <= -10 { k += 1; }
        let x = s.ra_batch[k];
        if ssa_is_gpr(x.from) && ssa_is_gpr(x.to) {
            // Moves through a spare register are faster than exchanges, but do not make code smaller.
            var cyc_used: u32 = pinned | written;
            for y in s.ra_batch {
                if y.from > -10 && ssa_is_gpr(y.from) { cyc_used |= (1 as u32) << (y.from as! u32); }
                if ssa_is_gpr(y.to) { cyc_used |= (1 as u32) << (y.to as! u32); }
            }
            let spare = if pos >= 0 { ssa_spare(s, pos, cyc_used, clobber_free) } else { -1 };
            if spare >= 0 {
                s.ra_emit_vol |= (1 as u32) << (spare as! u32);
                x64_mov_rr(a, true, spare as! u8, x.to as! u8);
                fwd.slot[spare] = fwd.slot[x.to as i64];
                fwd.zero[spare] = fwd.zero[x.to as i64];
                fwd.val[spare] = fwd.val[x.to as i64];
                fwd.vzero[spare] = fwd.vzero[x.to as i64];
                fwd.val2[spare] = fwd.val2[x.to as i64];
                fwd.vzero2[spare] = fwd.vzero2[x.to as i64];
                for j in 0..s.ra_batch.len { if s.ra_batch[j].from == x.to { s.ra_batch[j].from = spare; } }
                continue;
            }
            s.ra_emit_vol |= ((1 as u32) << (x.to as! u32)) | ((1 as u32) << (x.from as! u32));
            x64_xchg_rr(a, x.to as! u8, x.from as! u8);
            written |= (1 as u32) << (x.to as! u32);
            let ts = fwd.slot[x.to as i64]; let tz = fwd.zero[x.to as i64];
            fwd.slot[x.to as i64] = fwd.slot[x.from as i64]; fwd.zero[x.to as i64] = fwd.zero[x.from as i64];
            fwd.slot[x.from as i64] = ts; fwd.zero[x.from as i64] = tz;
            let tv = fwd.val[x.to as i64]; let tvz = fwd.vzero[x.to as i64];
            fwd.val[x.to as i64] = fwd.val[x.from as i64]; fwd.vzero[x.to as i64] = fwd.vzero[x.from as i64];
            fwd.val[x.from as i64] = tv; fwd.vzero[x.from as i64] = tvz;
            let tv2 = fwd.val2[x.to as i64]; let tvz2 = fwd.vzero2[x.to as i64];
            fwd.val2[x.to as i64] = fwd.val2[x.from as i64]; fwd.vzero2[x.to as i64] = fwd.vzero2[x.from as i64];
            fwd.val2[x.from as i64] = tv2; fwd.vzero2[x.from as i64] = tvz2;
            for j in 0..s.ra_batch.len {
                if j == k { continue; }
                if s.ra_batch[j].from == x.to { s.ra_batch[j].from = x.from; }
                else if s.ra_batch[j].from == x.from { s.ra_batch[j].from = x.to; }
            }
            s.ra_batch[k] = s.ra_batch[s.ra_batch.len - 1];
            s.ra_batch.pop();
            var q: i64 = 0;
            while q < s.ra_batch.len {
                if s.ra_batch[q].from == s.ra_batch[q].to {
                    if ssa_is_gpr(s.ra_batch[q].to) { written |= (1 as u32) << (s.ra_batch[q].to as! u32); }
                    s.ra_batch[q] = s.ra_batch[s.ra_batch.len - 1]; s.ra_batch.pop();
                } else { q += 1; }
            }
            continue;
        }
        // Free the destination by keeping its old content aside.
        ssa_fwd_clear(fwd);
        for j in 0..s.ra_batch.len {
            if s.ra_batch[j].from > -10 && ssa_same_place(s, s.ra_batch[j].from, x.to) {
                var y = s.ra_batch[j];
                y.to = 16 + SSA_SCRATCH as i64;
                ssa_move(s, a, y);
                break;
            }
        }
        for j in 0..s.ra_batch.len {
            if s.ra_batch[j].from > -10 && ssa_same_place(s, s.ra_batch[j].from, x.to) { s.ra_batch[j].from = 16 + SSA_SCRATCH as i64; }
        }
    }
    if phi_overflow {
        ssa_fwd_clear(fwd);
    } else if phi_cn > 0 {
        let pre = fwd;
        // Clear any stale pre-edge PHI values (including const/mem PHIs) and publish post-edge GPR PHI values.
        for p in 0..phi_cn {
            let res = phi_clear[p];
            for r in 0..16 {
                if fwd.val[r] == res { fwd.val[r] = -1; fwd.vzero[r] = false; }
                if fwd.val2[r] == res { fwd.val2[r] = -1; fwd.vzero2[r] = false; }
            }
        }
        for p in 0..phi_n {
            let res = phi_res[p];
            let pv = phi_val[p];
            let vz = s.values[res as i64].zero;
            for r in 0..16 {
                if ssa_fwd_has(pre, r, pv as i64, !vz) {
                    if fwd.val[r] < 0 { fwd.val[r] = res; fwd.vzero[r] = vz; }
                    else if fwd.val[r] != res && fwd.val2[r] < 0 { fwd.val2[r] = res; fwd.vzero2[r] = vz; }
                }
            }
            let d = phi_dst[p] as i64;
            if d >= 0 && d < 16 && fwd.val[d] != res && fwd.val2[d] != res {
                fwd.val2[d] = fwd.val[d];
                fwd.vzero2[d] = fwd.vzero[d];
                fwd.val[d] = res;
                fwd.vzero[d] = vz;
            }
        }
    }
    a.last_push_end = -1;
}

fn ssa_batch(s: Ssa&, x: SsaMove) {
    if s.ra_stored[x.result] && x.value == x.result && x.to == LOC_SLOT + x.value && x.pos >= 0 { return; }
    s.ra_batch.push(x);
}

// The place of a record of constants, which may be one that is there already.
fn ssa_table(a: X64Asm&, bytes: const u8[:]) -> i64 {
    while a.rodata.len & 7 != 0 { a.rodata.push(0); }
    var at = max(a.rodata.len - SSA_TABLES, 0);
    while at + bytes.len <= a.rodata.len {
        if a.rodata[at..at + bytes.len] == bytes { return at; }
        at += 8;
    }
    return x64_add_rodata(a, bytes);
}

// ---- Operands in memory ----

// The register for an address in memory 0, and what to add to it.
fn ssa_base(a: const X64Asm&, disp: i64) -> u8, i32 {
    if a.view > 0x7FFFFFFF && disp < -(SSA_FAR_ZERO / 2) { return R14, (disp + SSA_FAR_ZERO) as! i32; }
    let near = disp - a.view;
    if a.view != 0 && near >= -128 && near < 128 { return R14, near as! i32; }
    return R12, disp as! i32;
}

fn ssa_mem(s: const Ssa&, a: X64Asm&, wide: bool, prefix: u8, escape: bool, op: u8, reg: u8, index: i64, scale: u8, disp: i64, more: u8 = 0) {
    if prefix != 0 { a.code.push(prefix); }
    let i = if index >= 0 { index as! u8 } else { 0 };
    let base, rest = ssa_base(a, disp);
    if op == 0x88 && !escape { x64_rex_byte(a, wide, reg, i, base); } else { x64_rex(a, wide, reg, i, base); }
    if escape { a.code.push(0x0F); }
    a.code.push(op);
    if more != 0 { a.code.push(more); }
    if index >= 0 { x64_modrm_sib_disp(a, reg, base, i, rest, scale); }
    else { x64_modrm_disp(a, reg, base, rest); }
}

// The index register of a memory access, which may be a value of the function.
fn ssa_index(s: Ssa&, v: i64, pos: i64) -> i64 {
    if v < 0 { return -1; }
    let l = ssa_loc(s, v, pos);
    if !ssa_is_gpr(l) { s.failed = true; return 0; }
    return l;
}

fn ssa_load_operand(s: Ssa&, a: X64Asm&, wide: bool, op: u8, reg: u8, load: i64, pos: i64) {
    let x = s.values[load];
    ssa_mem(s, a, wide, 0, false, op, reg, ssa_index(s, x.a, pos), x.scale, x.b);
}

fn ssa_imm32(a: X64Asm&, x: u64) { let u = x as! u32; a.code.append([u as! u8, (u >> 8) as! u8, (u >> 16) as! u8, (u >> 24) as! u8]); }

// op reg, value where the value may be a register or a slot.
fn ssa_alu(s: Ssa&, a: X64Asm&, wide: bool, op: u8, reg: u8, l: i64) {
    if ssa_is_gpr(l) { x64_alu_rr(a, wide, op, reg, l as! u8); }
    else if ssa_is_memory(l) { x64_alu_rm(a, wide, op | 2, reg, RSP, ssa_offset(s, l)); }
    else { s.failed = true; }
}

// For the first operand of an operation of this width. With clear, the upper half of the register is zero after it.
fn ssa_to_reg(s: Ssa&, a: X64Asm&, wide: bool, reg: u8, l: i64, clear: bool = false) {
    if ssa_is_gpr(l) { if l != reg as i64 || clear { x64_mov_rr(a, wide, reg, l as! u8); } }
    else if ssa_is_memory(l) { x64_mov_rm(a, wide, reg, RSP, ssa_offset(s, l)); }
    else if l <= -10 { x64_mov_ri_opt(a, wide && s.values[-10 - l].imm > 0xFFFFFFFF, reg, s.values[-10 - l].imm); }
    else { s.failed = true; }
}

// Compares a value that was not computed on its own with zero.
fn ssa_zero_flags(s: Ssa&, a: X64Asm&, v: i64, pos: i64, whole: bool) {
    let x = s.values[v];
    if x.op == 0x2D { ssa_load_operand(s, a, false, 0x80, 7, v, pos); a.code.push(0); return; }
    if x.op == 0x28 || x.op == 0x29 { ssa_load_operand(s, a, whole && x.op == 0x29, 0x83, 7, v, pos); a.code.push(0); return; }
    let wide = whole && x.op == 0x83;
    if s.values[x.b].op == SO_CONST {
        let imm = s.values[x.b].imm;
        if s.values[x.a].folded && s.values[x.a].op == 0x2D { ssa_load_operand(s, a, false, 0xF6, 0, x.a, pos); a.code.push(imm as! u8); }
        else if s.values[x.a].folded { ssa_load_operand(s, a, wide, 0xF7, 0, x.a, pos); ssa_imm32(a, imm); }
        else { x64_test_ri(a, wide, ssa_index(s, x.a, pos) as! u8, imm as! i32); }
        return;
    }
    let p = ssa_index(s, x.a, pos) as! u8;
    if s.values[x.b].folded { ssa_load_operand(s, a, wide, 0x85, p, x.b, pos); }
    else { x64_test_rr(a, wide, p, ssa_index(s, x.b, pos) as! u8); }
}

// The flags after the last instruction tell whether r is zero: cc holds if it is not.
fn ssa_zero_known(a: X64Asm&, wide: bool, r: u8, cc: u8, exact: bool) {
    a.zero_end = a.code.len;
    a.zero_reg = r;
    a.zero_cc = cc;
    a.zero_wide = wide;
    a.zero_exact = exact;
}

// Compare r with zero for the condition cc. Returns the condition to use.
fn ssa_test_zero(a: X64Asm&, wide: bool, r: u8, cc: u8) -> u8 {
    let equal = cc == CC_E || cc == CC_NE;
    // A result of 32 bits has zeros above them.
    if a.zero_end == a.code.len && a.last_label_end < a.code.len && a.zero_reg == r && (wide || !a.zero_wide) && (equal || a.zero_exact && a.zero_wide == wide) {
        if a.zero_cc == CC_NE { return cc; }
        return if cc == CC_NE { a.zero_cc } else { a.zero_cc ^ 1 };
    }
    x64_test_rr(a, wide, r, r);
    ssa_zero_known(a, wide, r, CC_NE, true);
    return cc;
}

fn ssa_swap_cc(cc: u8) -> u8 {
    if cc == CC_B { return CC_A; }
    if cc == CC_A { return CC_B; }
    if cc == CC_AE { return CC_BE; }
    if cc == CC_BE { return CC_AE; }
    if cc == CC_L { return CC_G; }
    if cc == CC_G { return CC_L; }
    if cc == CC_GE { return CC_LE; }
    if cc == CC_LE { return CC_GE; }
    return cc;
}

// A jump that leaves the flags as they are.
fn ssa_jcc(a: X64Asm&, cc: u8, to: i64) {
    let known_z = a.zero_end == a.code.len && a.last_label_end < a.code.len;
    let known_c = a.cmp_end == a.code.len && a.last_label_end < a.code.len;
    x64_jcc(a, cc, to);
    if known_z { a.zero_end = a.code.len; }
    if known_c { a.cmp_end = a.code.len; }
}

// The result of integer comparison k, in the order of the opcodes from `i32.eq` on.
fn ssa_compare_known(k: i64, wide: bool, x: u64, y: u64) -> bool {
    let sx = if wide { x as! i64 } else { (x as! u32) as! i32 as i64 };
    let sy = if wide { y as! i64 } else { (y as! u32) as! i32 as i64 };
    let ux = if wide { x } else { x & 0xFFFFFFFF };
    let uy = if wide { y } else { y & 0xFFFFFFFF };
    if k == 0 { return ux == uy; }
    if k == 1 { return ux != uy; }
    if k == 2 { return sx < sy; }
    if k == 3 { return ux < uy; }
    if k == 4 { return sx > sy; }
    if k == 5 { return ux > uy; }
    if k == 6 { return sx <= sy; }
    if k == 7 { return ux <= uy; }
    return if k == 8 { sx >= sy } else { ux >= uy };
}

// Sets the flags for a comparison and returns its condition code.
fn ssa_flags(s: Ssa&, a: X64Asm&, v: i64, pos: i64, fwd: const SsaFwd&) -> u8 {
    let c = s.values[v];
    if ssa_tests(c.op) { return ssa_test_flags(s, a, v, pos); }
    if c.op >= 0x5B {
        let double = c.op >= 0x61;
        let k = if double { c.op - 0x61 } else { c.op - 0x5B };
        let swap = k == 2 || k == 4; // a < b is b > a
        let x = ssa_xmm(s, if swap { c.b } else { c.a }, pos);
        let y = if swap { c.a } else { c.b };
        if s.values[y].op == SO_CONST {
            if double { x64_sse_scalar_rip(a, 0x66, 0x2E, x, x64_add_u64_rodata(a, s.values[y].imm)); }
            else { x64_ucomiss_rip(a, x, x64_add_u32_rodata(a, s.values[y].imm as! u32)); }
        } else if double { x64_ucomisd(a, x, ssa_xmm(s, y, pos)); }
        else { x64_ucomiss(a, x, ssa_xmm(s, y, pos)); }
        if k == 0 { return 0xFE; }
        if k == 1 { return 0xFD; }
        return if k == 2 || k == 3 { CC_A } else { CC_AE };
    }
    let wide = c.op >= 0x51;
    let k = c.op - (if wide { 0x51 } else { 0x46 });
    var cc = CC_E;
    if k == 1 { cc = CC_NE; } else if k == 2 { cc = CC_L; } else if k == 3 { cc = CC_B; } else if k == 4 { cc = CC_G; } else if k == 5 { cc = CC_A; }
    else if k == 6 { cc = CC_LE; } else if k == 7 { cc = CC_BE; } else if k == 8 { cc = CC_GE; } else if k == 9 { cc = CC_AE; }
    let x = s.values[c.a];
    if s.values[c.b].op == SO_CONST {
        let imm = s.values[c.b].imm;
        if x.folded && imm == 0 { ssa_zero_flags(s, a, c.a, pos, wide); return cc; }
        if x.folded && x.op == 0x2D { ssa_load_operand(s, a, false, 0x80, 7, c.a, pos); a.code.push(imm as! u8); return cc; }
        if x.folded {
            let small = ssa_signed(true, imm);
            let short = small >= -128 && small <= 127;
            ssa_load_operand(s, a, wide, if short { 0x83 } else { 0x81 }, 7, c.a, pos);
            if short { a.code.push(imm as! u8); } else { ssa_imm32(a, imm); }
            return cc;
        }
        let l = ssa_fwd_loc(s, fwd, c.a, pos);
        if ssa_is_gpr(l) {
            if imm == 0 { return ssa_test_zero(a, wide, l as! u8, cc); }
            let r = l as! u8;
            let im = imm as! i32;
            if a.cmp_end == a.code.len && a.last_label_end < a.code.len && a.cmp_wide == wide && a.cmp_is_imm && a.cmp_a == r && a.cmp_imm == im { return cc; }
            x64_cmp_ri(a, wide, r, im);
            a.cmp_end = a.code.len;
            a.cmp_a = r;
            a.cmp_wide = wide;
            a.cmp_is_imm = true;
            a.cmp_imm = im;
        }
        else if ssa_is_memory(l) { x64_alu_mi(a, wide, 7, RSP, ssa_offset(s, l), imm as! i32); }
        else if l <= -10 {
            // Two constants, which only the allocator could see.
            x64_cmp_rr(a, true, RSP, RSP);
            return if ssa_compare_known(k, wide, s.values[-10 - l].imm, imm) { CC_E } else { CC_NE };
        }
        else { s.failed = true; }
        return cc;
    }
    if s.values[c.b].folded { ssa_load_operand(s, a, wide, 0x3B, ssa_index(s, c.a, pos) as! u8, c.b, pos); return cc; }
    if x.folded { ssa_load_operand(s, a, wide, 0x39, ssa_index(s, c.b, pos) as! u8, c.a, pos); return cc; }
    let p = ssa_index(s, c.a, pos) as! u8;
    let ql = ssa_fwd_loc(s, fwd, c.b, pos);
    if ssa_is_gpr(ql) {
        let q = ql as! u8;
        if a.cmp_end == a.code.len && a.last_label_end < a.code.len && a.cmp_wide == wide && !a.cmp_is_imm {
            if a.cmp_a == p && a.cmp_b == q { return cc; }
            if a.cmp_a == q && a.cmp_b == p { return ssa_swap_cc(cc); }
        }
        x64_alu_rr(a, wide, 0x39, p, q);
        a.cmp_end = a.code.len;
        a.cmp_a = p;
        a.cmp_b = q;
        a.cmp_wide = wide;
        a.cmp_is_imm = false;
        return cc;
    }
    ssa_alu(s, a, wide, 0x39, p, ql);
    return cc;
}

// The condition code for a value that is not zero.
fn ssa_condition(s: Ssa&, a: X64Asm&, v: i64, pos: i64, fwd: const SsaFwd&) -> u8 {
    let x = s.values[v];
    if x.folded && ssa_compares(x.op) { return ssa_flags(s, a, v, pos, fwd); }
    if x.folded { ssa_zero_flags(s, a, v, pos, false); return CC_NE; }
    let l = ssa_fwd_loc(s, fwd, v, pos);
    if ssa_is_gpr(l) { return ssa_test_zero(a, false, l as! u8, CC_NE); }
    else if ssa_is_memory(l) { x64_alu_mi(a, false, 7, RSP, ssa_offset(s, l), 0); }
    else { s.failed = true; }
    return CC_NE;
}

// Jumps to yes if any part of a condition joined by `or` holds, or to no if any part of one joined by `and` does not.
recursive fn ssa_emit_joined(s: Ssa&, a: X64Asm&, v: i64, pos: i64, any: bool, yes: i64, no: i64, fwd: const SsaFwd&) {
    let x = s.values[v];
    if x.folded && x.scale == 1 && (x.op == 0x71 || x.op == 0x72) {
        ssa_emit_joined(s, a, x.a, pos, any, yes, no, fwd);
        ssa_emit_joined(s, a, x.b, pos, any, yes, no, fwd);
        return;
    }
    let cc = ssa_condition(s, a, v, pos, fwd);
    let to = if any { yes } else { no };
    if cc < 0xFD { ssa_jcc(a, if any { cc } else { cc ^ 1 }, to); return; }
    if (cc == 0xFD) == any {
        x64_jcc(a, CC_P, to);
        x64_jcc(a, CC_NE, to);
        return;
    }
    let skip = x64_new_label(a);
    x64_jcc(a, CC_P, skip);
    x64_jcc(a, CC_E, to);
    x64_bind(a, skip);
}

fn ssa_lea(a: X64Asm&, wide: bool, d: u8, base: u8, index: u8, scale: u8, disp: i32) {
    x64_rex(a, wide, d, index, base);
    a.code.push(0x8D);
    x64_modrm_sib_disp(a, d, base, index, disp, scale);
}

fn ssa_emit_binary(s: Ssa&, a: X64Asm&, v: i64, pos: i64, traps: X64Traps, fwd: const SsaFwd&) {
    let x = s.values[v];
    let w32 = x.op <= 0x78;
    let wide = !w32;
    let k = x.op - (if w32 { 0x6A } else { 0x7C });
    let d = ssa_result_gpr(s, v, pos, k >= 13 || k >= 10 && s.values[x.b].op != SO_CONST);
    if k >= 3 && k <= 6 {
        let q = ssa_index(s, x.b, pos + 1) as! u8;
        var by: i64 = 0; // the divisor, if it is known
        if s.values[x.b].op == SO_MOVI { by = ssa_signed(w32, s.values[s.values[x.b].a].imm); }
        if by == 0 {
            x64_test_rr(a, wide, q, q);
            x64_jcc(a, CC_E, traps.divide);
        }
        if (k == 3 || k == 5) && by != 0 && by != -1 {
            if wide { x64_cqo(a); } else { x64_cdq(a); }
            x64_idiv(a, wide, q);
        } else if k == 3 || k == 5 {
            // The smallest number divided by -1 does not fit.
            let fine = x64_new_label(a);
            let done = x64_new_label(a);
            x64_cmp_ri(a, wide, q, -1);
            x64_jcc(a, CC_NE, fine);
            if k == 3 {
                x64_alu_ri(a, wide, 0, RAX, 0);
                x64_rex(a, wide, 0, 0, RAX); a.code.append([0xF7, 0xD8]); // neg
                x64_jcc(a, CC_O, traps.overflow);
            } else { x64_xor_rr(a, false, RDX, RDX); }
            x64_jmp(a, done);
            x64_bind(a, fine);
            if wide { x64_cqo(a); } else { x64_cdq(a); }
            x64_idiv(a, wide, q);
            x64_bind(a, done);
        } else {
            x64_xor_rr(a, false, RDX, RDX);
            x64_div(a, wide, q);
        }
        return;
    }
    if k >= 10 {
        let sub: u8 = if k == 10 { 4 } else if k == 11 { 7 } else if k == 12 { 5 } else if k == 13 { 0 } else { 1 };
        if s.values[x.b].op == SO_CONST {
            let n = (s.values[x.b].imm & (if wide { 63 } else { 31 })) as! u8;
            let p = ssa_fwd_loc(s, fwd, x.a, pos);
            if k == 10 && n <= 3 && ssa_is_gpr(p) && p != d as i64 {
                if n == 1 { ssa_lea(a, wide, d, p as! u8, p as! u8, 0, 0); return; }
                if wide { x64_lea_scaled(a, d, p as! u8, n, 0); return; }
            }
            if a.isa >= 3 && k >= 13 && n != 0 && ssa_is_gpr(p) && p != d as i64 {
                x64_vex_rrr(a, 3, 3, wide, 0xF0, d, 0, p as! u8); // rorx
                a.code.push(if k == 14 { n } else { (if wide { 64 } else { 32 }) - n });
                return;
            }
            ssa_to_reg(s, a, wide, d, p, !wide && n == 0);
            if n != 0 {
                x64_shift_imm(a, wide, sub, d, n);
                if k <= 12 { ssa_zero_known(a, wide, d, CC_NE, false); }
            }
            return;
        }
        if a.isa >= 3 && k <= 12 {
            let pp: u8 = if sub == 4 { 1 } else if sub == 7 { 2 } else { 3 };
            let cnt = ssa_index(s, x.b, pos) as! u8;
            if s.values[x.a].folded {
                let l = s.values[x.a];
                let idx = ssa_index(s, l.a, pos);
                let i = if idx >= 0 { idx as! u8 } else { 0 };
                let base, rest = ssa_base(a, l.b);
                a.code.push(0xC4);
                a.code.push((0xE0 ^ ((d & 8) << 4) ^ ((i & 8) << 3) ^ ((base & 8) << 2)) | 2);
                a.code.push((if wide { 0x80 } else { 0 }) | ((cnt ^ 15) << 3) | pp);
                a.code.push(0xF7);
                if idx >= 0 { x64_modrm_sib_disp(a, d, base, i, rest, l.scale); }
                else { x64_modrm_disp(a, d, base, rest); }
                return;
            }
            x64_vex_rrr(a, 2, pp, wide, 0xf7, d, cnt, ssa_index(s, x.a, pos) as! u8);
            return;
        }
        ssa_to_reg(s, a, wide, d, ssa_fwd_loc(s, fwd, x.a, pos + 1));
        x64_shift_cl(a, wide, sub, d);
        return;
    }
    var p = ssa_fwd_loc(s, fwd, x.a, pos);
    if s.values[x.b].op == SO_CONST {
        let imm = s.values[x.b].imm as! i32;
        if k == 0 && ssa_is_gpr(p) && p != d as i64 { x64_lea_disp_w(a, wide, d, p as! u8, imm); return; }
        if k == 2 {
            if !ssa_is_gpr(p) { ssa_to_reg(s, a, wide, d, p); p = d as i64; }
            if imm == 3 || imm == 5 || imm == 9 {
                let sc: u8 = if imm == 3 { 1 } else if imm == 5 { 2 } else { 3 };
                ssa_lea(a, wide, d, p as! u8, p as! u8, sc, 0);
                return;
            }
            x64_imul_rri(a, wide, d, p as! u8, imm);
            return;
        }
        ssa_to_reg(s, a, wide, d, p);
        x64_alu_ri(a, wide, if k == 0 { 0 } else if k == 1 { 5 } else if k == 7 { 4 } else if k == 8 { 1 } else { 6 }, d, imm);
        ssa_zero_known(a, wide, d, CC_NE, k >= 7);
        return;
    }
    let op: u8 = if k == 0 { 0x01 } else if k == 1 { 0x29 } else if k == 7 { 0x21 } else if k == 8 { 0x09 } else { 0x31 };
    if s.values[x.b].folded {
        ssa_to_reg(s, a, wide, d, p);
        let l = s.values[x.b];
        let i = ssa_index(s, l.a, pos + 1);
        if k == 2 { ssa_mem(s, a, wide, 0, true, 0xAF, d, i, l.scale, l.b); }
        else { ssa_mem(s, a, wide, 0, false, op | 2, d, i, l.scale, l.b); ssa_zero_known(a, wide, d, CC_NE, k >= 7); }
        return;
    }
    var q = ssa_fwd_loc(s, fwd, x.b, pos);
    if q == d as i64 && p != d as i64 {
        if k == 1 {
            x64_rex(a, wide, 0, 0, d); a.code.push(0xF7); x64_modrm_reg(a, 3, d); // neg
        }
        let t = p; p = q; q = t;
        if k == 1 { ssa_alu(s, a, wide, 0x01, d, q); return; }
    }
    if k == 0 && ssa_is_gpr(p) && ssa_is_gpr(q) && p != d as i64 { ssa_lea(a, wide, d, p as! u8, q as! u8, 0, 0); return; }
    if p != d as i64 { ssa_to_reg(s, a, wide, d, p); }
    if k == 2 {
        if ssa_is_gpr(q) { x64_imul_rr(a, wide, d, q as! u8); }
        else { x64_rex(a, wide, d, 0, RSP); a.code.append([0x0F, 0xAF]); x64_modrm_disp(a, d, RSP, ssa_offset(s, q)); }
        return;
    }
    ssa_alu(s, a, wide, op, d, q);
    ssa_zero_known(a, wide, d, CC_NE, k >= 7);
}

// The register of a result. Early results have theirs before the operands are free.
fn ssa_result_gpr(s: Ssa&, v: i64, pos: i64, early: bool = false) -> u8 {
    let l = ssa_loc(s, v, pos + 2);
    if s.values[v].op >= 0x6D && s.values[v].op <= 0x70 || s.values[v].op >= 0x7F && s.values[v].op <= 0x82 { return 0; }
    if !ssa_is_gpr(l) { s.failed = true; return 0; }
    return l as! u8;
}

fn ssa_result_xmm(s: Ssa&, v: i64, pos: i64) -> u8 {
    let l = ssa_loc(s, v, pos + 2);
    if !ssa_is_xmm(l) { s.failed = true; return 0; }
    return (l - 16) as! u8;
}

fn ssa_xmm(s: Ssa&, v: i64, pos: i64) -> u8 {
    let l = ssa_loc(s, v, pos);
    if !ssa_is_xmm(l) { s.failed = true; return 0; }
    return (l - 16) as! u8;
}

// Copies 4 to 128 bytes: reads everything, then writes, with the last part overlapping the one before.
// The last part is written first, so that nothing is written if the end is outside memory.
// XMM12 to XMM15 are enough for that. Programs that erase secrets count on it, so more than 64 bytes take their upper
// halves too, which are zero again at the end.
fn ssa_emit_copy(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let to = ssa_index(s, x.a, pos);
    let from = ssa_index(s, x.b, pos);
    let to_disp = (x.imm as! u32) as! i32 as i64;
    let from_disp = ((x.imm >> 32) as! u32) as! i32 as i64;
    let n = x.c;
    let unit: i64 = if n > 64 { 32 } else if n >= 16 { 16 } else if n >= 8 { 8 } else { 4 };
    let parts = (n + unit - 1) / unit;
    for side in 0..2 {
        for n0 in 0..parts {
            let k = if side == 0 { n0 } else { parts - 1 - n0 };
            let at = min(k * unit, n - unit);
            let r = (if k < 4 { 12 + k } else { k - 4 }) as! u8;
            let i = if side == 0 { from } else { to };
            let scale = if side == 0 { x.scale >> 2 } else { x.scale & 3 };
            let disp = (if side == 0 { from_disp } else { to_disp }) + at;
            if unit == 32 { ssa_mem_wide(a, if side == 0 { 0x6F } else { 0x7F }, r, i, scale, disp); }
            else if unit == 16 { ssa_mem(s, a, false, 0, true, if side == 0 { 0x10 } else { 0x11 }, r, i, scale, disp); }
            else if unit == 8 { if side == 0 { ssa_mem(s, a, false, 0xF3, true, 0x7E, r, i, scale, disp); } else { ssa_mem(s, a, false, 0x66, true, 0xD6, r, i, scale, disp); } }
            else { ssa_mem(s, a, false, 0x66, true, if side == 0 { 0x6E } else { 0x7E }, r, i, scale, disp); }
        }
    }
    if unit == 32 { a.code.append([0xC5, 0xF8, 0x77]); } // vzeroupper
}

// vmovdqu with 32 bytes.
fn ssa_mem_wide(a: X64Asm&, op: u8, reg: u8, index: i64, scale: u8, disp: i64) {
    let i = if index >= 0 { index as! u8 } else { 0 };
    let base, rest = ssa_base(a, disp);
    a.code.append([0xC4, 0xE1 ^ ((reg & 8) << 4 | (i & 8) << 3 | (base & 8) << 2), 0x7E, op]);
    if index >= 0 { x64_modrm_sib_disp(a, reg, base, i, rest, scale); }
    else { x64_modrm_disp(a, reg, base, rest); }
}

// Makes 4 to 128 bytes zero, the last part first.
fn ssa_emit_clear(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let to = ssa_index(s, x.a, pos);
    let to_disp = (x.imm as! u32) as! i32 as i64;
    let n = x.c;
    let unit: i64 = if n >= 16 { 16 } else if n >= 8 { 8 } else { 4 };
    x64_sse_op(a, 0, 0x57, 15, 15);
    var k = (n + unit - 1) / unit - 1;
    while k >= 0 {
        let disp = to_disp + min(k * unit, n - unit);
        if unit == 16 { ssa_mem(s, a, false, 0, true, 0x11, 15, to, x.scale, disp); }
        else { ssa_mem(s, a, false, 0x66, true, if unit == 8 { 0xD6 } else { 0x7E }, 15, to, x.scale, disp); }
        k -= 1;
    }
}

fn ssa_emit_load(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let i = ssa_index(s, x.a, pos);
    if x.op > 0xFD00 { ssa_emit_simd_load(s, a, v, pos); return; }
    if x.ty != ST_INT {
        let d = ssa_result_xmm(s, v, pos);
        if x.ty == ST_V128 { ssa_mem(s, a, false, 0, true, 0x10, d, i, x.scale, x.b); }
        else { ssa_mem(s, a, false, if x.ty == ST_F32 { 0xF3 } else { 0xF2 }, true, 0x10, d, i, x.scale, x.b); }
        return;
    }
    let d = ssa_result_gpr(s, v, pos);
    let op = x.op;
    if op == 0x28 || op == 0x35 { ssa_mem(s, a, false, 0, false, 0x8B, d, i, x.scale, x.b); }
    else if op == 0x29 { ssa_mem(s, a, true, 0, false, 0x8B, d, i, x.scale, x.b); }
    else if op == 0x34 { ssa_mem(s, a, true, 0, false, 0x63, d, i, x.scale, x.b); }
    else {
        let wide = op == 0x30 || op == 0x32;
        let code: u8 = if op == 0x2C || op == 0x30 { 0xBE } else if op == 0x2D || op == 0x31 { 0xB6 } else if op == 0x2E || op == 0x32 { 0xBF } else { 0xB7 };
        ssa_mem(s, a, wide, 0, true, code, d, i, x.scale, x.b);
    }
}

fn ssa_emit_store(s: Ssa&, a: X64Asm&, v: i64, pos: i64) {
    let x = s.values[v];
    let i = ssa_index(s, x.a, pos);
    let op = x.op;
    if op >= 0xFD58 { ssa_emit_lane_store(s, a, v, pos); return; }
    let size = ssa_store_size(op);
    let y = s.values[x.c];
    if y.folded {
        let k = y.op - (if size == 8 { 0x7C } else { 0x6A });
        let sub: u8 = if k == 0 { 0 } else if k == 1 { 5 } else if k == 7 { 4 } else if k == 8 { 1 } else { 6 };
        if s.values[y.b].op == SO_CONST {
            let imm = s.values[y.b].imm;
            let small = ssa_signed(true, imm);
            let short = small >= -128 && small <= 127;
            ssa_mem(s, a, size == 8, 0, false, if short { 0x83 } else { 0x81 }, sub, i, x.scale, x.b);
            if short { a.code.push(imm as! u8); } else { ssa_imm32(a, imm); }
        } else { ssa_mem(s, a, size == 8, 0, false, sub << 3 | 1, ssa_index(s, y.b, pos) as! u8, i, x.scale, x.b); }
        return;
    }
    if y.op == SO_CONST {
        if size == 1 { ssa_mem(s, a, false, 0, false, 0xC6, 0, i, x.scale, x.b); a.code.push(y.imm as! u8); }
        else if size == 2 { ssa_mem(s, a, false, 0x66, false, 0xC7, 0, i, x.scale, x.b); a.code.push(y.imm as! u8); a.code.push((y.imm >> 8) as! u8); }
        else { ssa_mem(s, a, size == 8, 0, false, 0xC7, 0, i, x.scale, x.b); ssa_imm32(a, y.imm); }
        return;
    }
    if y.ty != ST_INT {
        let r = ssa_xmm(s, x.c, pos);
        if y.ty == ST_V128 { ssa_mem(s, a, false, 0, true, 0x11, r, i, x.scale, x.b); }
        else { ssa_mem(s, a, false, if y.ty == ST_F32 { 0xF3 } else { 0xF2 }, true, 0x11, r, i, x.scale, x.b); }
        return;
    }
    let r = ssa_index(s, x.c, pos) as! u8;
    if size == 1 { ssa_mem(s, a, false, 0, false, 0x88, r, i, x.scale, x.b); }
    else if size == 2 { ssa_mem(s, a, false, 0x66, false, 0x89, r, i, x.scale, x.b); }
    else { ssa_mem(s, a, size == 8, 0, false, 0x89, r, i, x.scale, x.b); }
}

fn ssa_emit_other(s: Ssa&, a: X64Asm&, v: i64, pos: i64, fwd: const SsaFwd&) {
    let x = s.values[v];
    let op = x.op;
    if (op == 0xA7 || op == 0xAC) && s.values[x.a].folded {
        ssa_load_operand(s, a, op == 0xAC, if op == 0xAC { 0x63 } else { 0x8B }, ssa_result_gpr(s, v, pos), x.a, pos);
        return;
    }
    if op == 0xA7 { ssa_to_reg(s, a, false, ssa_result_gpr(s, v, pos), ssa_fwd_loc(s, fwd, x.a, pos), true); return; }
    if op == 0xAC {
        let d = ssa_result_gpr(s, v, pos);
        let l = ssa_fwd_loc(s, fwd, x.a, pos);
        if ssa_is_gpr(l) { x64_movsx_r32(a, d, l as! u8); }
        else { x64_rex(a, true, d, 0, RSP); a.code.push(0x63); x64_modrm_disp(a, d, RSP, ssa_offset(s, l)); }
        return;
    }
    if op == 0xC0 || op == 0xC1 || op == 0xC2 || op == 0xC3 {
        let d = ssa_result_gpr(s, v, pos);
        let p = ssa_index(s, x.a, pos) as! u8;
        if op == 0xC0 || op == 0xC2 { x64_movsx_r8(a, op == 0xC2, d, p); } else { x64_movsx_r16(a, op == 0xC3, d, p); }
        return;
    }
    if op >= 0x67 && op <= 0x69 || op >= 0x79 && op <= 0x7B {
        let wide = op >= 0x79;
        let d = ssa_result_gpr(s, v, pos);
        let p = ssa_index(s, x.a, pos) as! u8;
        let k = if wide { op - 0x79 } else { op - 0x67 };
        if k == 2 { a.code.push(0xF3); x64_rex(a, wide, d, 0, p); a.code.append([0x0F, 0xB8]); x64_modrm_reg(a, d, p); return; }
        if a.isa >= 3 { a.code.push(0xF3); x64_rex(a, wide, d, 0, p); a.code.append([0x0F, if k == 0 { 0xBD } else { 0xBC }]); x64_modrm_reg(a, d, p); return; }
        // The result of bsr and bsf is not defined for zero.
        let some = x64_new_label(a);
        let done = x64_new_label(a);
        x64_test_rr(a, wide, p, p);
        x64_jcc(a, CC_NE, some);
        x64_mov_ri32(a, d, if wide { 64 } else { 32 });
        x64_jmp(a, done);
        x64_bind(a, some);
        if k == 0 { x64_bsr(a, wide, d, p); x64_alu_ri(a, wide, 6, d, if wide { 63 } else { 31 }); } else { x64_bsf(a, wide, d, p); }
        x64_bind(a, done);
        return;
    }
    if op == 0xB6 || op == 0xBB { x64_sse_op(a, if op == 0xB6 { 0xF2 } else { 0xF3 }, 0x5A, ssa_result_xmm(s, v, pos), ssa_xmm(s, x.a, pos)); return; }
    if op == 0xBC { x64_movd_gpr_xmm(a, ssa_result_gpr(s, v, pos), ssa_xmm(s, x.a, pos)); return; }
    if op == 0xBD { x64_movq_gpr_xmm(a, ssa_result_gpr(s, v, pos), ssa_xmm(s, x.a, pos)); return; }
    if op == 0xBE { x64_movd_xmm_gpr(a, ssa_result_xmm(s, v, pos), ssa_index(s, x.a, pos) as! u8); return; }
    if op == 0xBF { x64_movq_xmm_gpr(a, ssa_result_xmm(s, v, pos), ssa_index(s, x.a, pos) as! u8); return; }
    s.failed = true;
}

// ---- The function ----

const SSA_SAVES: u8[8] = [3, 5, 6, 8, 9, 10, 13, 14];
const SSA_LOST: u8[5] = [5, 6, 10, 8, 9]; // what a function with a stack entry may change, the last two in a library
const SSA_LOST_SIX: u8[4] = [5, 8, 9, 10]; // same when RSI is volatile and R10 is preserved
const SSA_LOST_WIDE: u8[3] = [5, 8, 9];   // same when RSI and R10 are volatile in SSA

// Gives the stack and the registers back to the caller.
fn ssa_leave(s: const Ssa&, a: X64Asm&) {
    a.last_push_end = -1;
    if s.bare { return; }
    if s.ra_frame > 0 { x64_add_ri(a, true, RSP, s.ra_frame as! i32); }
    var k = SSA_SAVES.len - 1;
    while k >= 0 { if s.ra_used >> (SSA_SAVES[k] as u32) & 1 != 0 { x64_pop(a, SSA_SAVES[k]); } k -= 1; }
}

// Where a jump to a block ends up after blocks without code: -1 for a trap.
fn ssa_target(s: const Ssa&, b: i64) -> i64 {
    var x = b;
    for _ in 0..32 {
        if s.blocks[x].moves >= 0 || s.blocks[x].to - s.blocks[x].from != 4 { return x; }
        if s.blocks[x].term == SO_TRAP { return -1; }
        if s.blocks[x].term != SO_JUMP { return x; }
        x = s.blocks[x].s0;
    }
    return b;
}

fn ssa_label(s: const Ssa&, b: i64, trap: i64) -> i64 {
    let x = ssa_target(s, b);
    if x < 0 { return trap; }
    if s.bare && s.blocks[x].bare_ret >= 0 { return s.blocks[x].bare_ret; }
    return if s.bare && s.blocks[x].entry >= 0 { s.blocks[x].entry } else { s.blocks[x].label };
}

fn ssa_enter(s: const Ssa&, a: X64Asm&) {
    // The stack has room for far more than one frame below its limit.
    a.last_push_end = -1;
    for r in SSA_SAVES { if s.ra_used >> (r as u32) & 1 != 0 { x64_push(a, r); } }
    if s.ra_frame > 0 { x64_sub_ri(a, true, RSP, s.ra_frame as! i32); }
    if s.ra_checked {
        x64_alu_rm(a, true, 0x3B, RSP, R15, XL_FLOOR);
        x64_jcc(a, CC_B, s.stack_trap);
    }
    for k in 0..s.ra_enter_vals.len {
        let v = s.ra_enter_vals[k];
        let r = s.ra_enter_regs[k] as! u8;
        x64_mov_mr(a, true, RSP, s.ra_home[v] as! i32, r);
    }
    a.last_push_end = -1;
}

inline fn ssa_in_frame(s: const Ssa&, l: i64) -> bool { return l >= LOC_SLOT || l >= 0 && l < 16 && s.pres >> (l as u32) & 1 != 0; }

// Finds the blocks that need no frame because no block on the way to them, nor they themselves, writes a register
// that the function preserves, writes a slot or calls. Only useful when the function can return from one of them.
fn ssa_find_bare(s: Ssa&, layout: const i64[:]) {
    for b in s.ra_layout { s.blocks[b].bare = false; s.blocks[b].entry = -1; s.blocks[b].bare_ret = -1; }
    if s.ra_used & s.pres == 0 && !s.ra_checked && s.ra_out_bytes == 0 && s.ra_frame == 0 || ssa_rest(s.results) > 0 { return; }
    s.marks.clear();
    s.marks.resize(s.blocks.len, 0);
    s.work.clear();
    for b in s.ra_layout {
        var need = false;
        for i in s.blocks[b].from / 4..s.blocks[b].to / 4 {
            let c = s.ra_code[i];
            if c.op == 0 { continue; }
            if c.op == SO_CALL || c.op == 0x40 || c.op == 0xFC0A || c.op == 0xFC0B || c.clobber & s.pres != 0 { need = true; }
            for d in c.defs..c.defs + c.defs_len {
                let v = s.ra_defs[d].value;
                if !(c.op == SO_ENTRY && ssa_on_stack(s, v)) && (s.ra_stored[v] || ssa_in_frame(s, ssa_loc(s, v, i * 4 + 2))) { need = true; }
            }
        }
        if need { s.marks[b] = 1; s.work.push(b); }
    }
    for v in 0..s.values.len {
        if s.ra_stored[v] && s.values[v].op == SO_PHI && s.marks[s.values[v].bb] == 0 { s.marks[s.values[v].bb] = 1; s.work.push(s.values[v].bb); }
    }
    for x in s.ra_edges {
        // A block without a frame makes it before the moves at its end if the next one needs it.
        let b = if x.pos & 1 == 1 { s.blocks[x.pos >> 1].s0 } else { x.pos >> 1 };
        if ssa_in_frame(s, x.to) && s.marks[b] == 0 { s.marks[b] = 1; s.work.push(b); }
    }
    for x in s.ra_moves {
        let b = ssa_block_at(s, x.pos);
        if ssa_in_frame(s, x.to) && s.marks[b] == 0 { s.marks[b] = 1; s.work.push(b); }
    }
    var own_need: bool[>..] = [];
    own_need.resize(s.blocks.len, false);
    for b in s.ra_layout { if s.marks[b] != 0 { own_need[b] = true; } }
    while s.work.len > 0 {
        let b = s.work[s.work.len - 1];
        s.work.pop();
        for k in 0..ssa_succ_count(s, b) {
            let t = ssa_succ(s, b, k);
            if s.marks[t] == 0 { s.marks[t] = 1; s.work.push(t); }
        }
    }
    // Clean shared SO_RET blocks: need no frame of their own and read no preserved/frame state,
    // so bare predecessors can return through a dedicated bare_ret copy instead of poisoning the whole fast path.
    var clean_ret: bool[>..] = [];
    clean_ret.resize(s.blocks.len, false);
    var bad_ret: bool[>..] = [];
    bad_ret.resize(s.blocks.len, false);
    for x in s.ra_edges {
        if (x.pos & 1) == 0 { bad_ret[x.pos >> 1] = true; }
        else if s.marks[x.pos >> 1] == 0 && (ssa_in_frame(s, x.from) || ssa_in_frame(s, x.to)) {
            let tt = ssa_target(s, s.blocks[x.pos >> 1].s0);
            if tt >= 0 { bad_ret[tt] = true; }
        }
    }
    for x in s.ra_moves {
        if ssa_in_frame(s, x.from) || ssa_in_frame(s, x.to) { bad_ret[ssa_block_at(s, x.pos)] = true; }
    }
    for b in layout {
        if s.marks[b] != 1 || own_need[b] || bad_ret[b] { continue; }
        let blk = s.blocks[b];
        if blk.term != SO_RET || blk.phis >= 0 || (blk.to - blk.from) / 4 > 16 { continue; }
        var ok = true;
        if !blk.pure_ret {
            for i in blk.from / 4..blk.to / 4 {
                let c = s.ra_code[i];
                if c.op == 0 { continue; }
                for u in c.uses..c.uses + c.uses_len {
                    let x = s.ra_uses[u];
                    let loc = ssa_loc(s, x.value, i * 4 + (if x.late { 2 } else { 0 }));
                    if ssa_in_frame(s, loc) && !(loc >= LOC_SLOT && ssa_on_stack(s, x.value)) { ok = false; break; }
                }
                if !ok { break; }
            }
        }
        if ok { clean_ret[b] = true; }
    }
    // Each block that needs the frame gets one more entry for jumps from blocks without it.
    var returns = false;
    var bare_rets: i64[>..] = [];
    let bare_min = max(0.002, s.blocks[0].freq * 0.05);
    for b in layout {
        if s.marks[b] != 0 { continue; }
        if s.blocks[b].term == SO_RET && !ssa_rare(s, b) { returns = true; }
        if s.blocks[b].term == SO_JUMP {
            let raw_t = s.blocks[b].s0;
            let t = ssa_target(s, raw_t);
            if t >= 0 && clean_ret[t] {
                if s.marks[t] == 1 { s.marks[t] = 3; bare_rets.push(t); }
                let ef = if raw_t != t { s.blocks[raw_t].freq } else { s.blocks[b].freq };
                if !s.blocks[b].cold && ef >= bare_min { returns = true; }
            }
            continue;
        }
        for k in 0..ssa_succ_count(s, b) {
            let raw_t = ssa_succ(s, b, k);
            let t = ssa_target(s, raw_t);
            if t >= 0 && clean_ret[t] {
                if s.marks[t] == 1 { s.marks[t] = 3; bare_rets.push(t); }
                var ef = if raw_t != t { s.blocks[raw_t].freq } else { s.blocks[b].freq };
                if raw_t == t && s.blocks[b].term == SO_BRANCH {
                    let other = ssa_succ(s, b, 1 - k);
                    if other >= 0 && other != t { ef = max(0.0, s.blocks[b].freq - s.blocks[other].freq); }
                }
                if !s.blocks[b].cold && ef >= bare_min { returns = true; }
            } else if t >= 0 && s.marks[t] == 1 {
                s.marks[t] = 2;
                s.work.push(t);
            }
        }
    }
    if returns && s.work.len + bare_rets.len <= SSA_MAX_ENTRIES {
        for b in s.ra_layout { s.blocks[b].bare = s.marks[b] == 0; }
        for b in s.work { s.blocks[b].entry = 0; }
        for b in bare_rets { s.blocks[b].bare_ret = 0; }
    }
}

fn ssa_edge_moves(s: Ssa&, a: X64Asm&, order: const i64[:], place: i64, fwd: SsaFwd&) {
    var k = ssa_lower_bound(order, place << 32);
    while k < order.len && order[k] >> 32 == place { ssa_batch(s, s.ra_edges[order[k] & 0xFFFFFFFF]); k += 1; }
    if s.ra_batch.len == 0 { return; }
    let here = s.blocks[place >> 1];
    // A result that is already in its register has no move, and nothing at the return says that it is there.
    var pinned: u32 = 0;
    let t = if place & 1 == 1 { here.s0 } else { place >> 1 };
    if t >= 0 && s.blocks[t].pure_ret {
        let c = s.ra_code[s.blocks[t].from / 4];
        for u in c.uses..c.uses + c.uses_len {
            let r = s.ra_uses[u].fixed as i64;
            if ssa_is_gpr(r) { pinned |= (1 as u32) << (r as! u32); }
        }
    }
    ssa_run(s, a, fwd, if place & 1 == 1 { here.to - 1 } else { here.from }, 0, pinned);
}

// Stores values made at pos, or at the start of a block, that keep a copy in their slot.
fn ssa_keep(s: Ssa&, a: X64Asm&, v: i64, pos: i64, fwd: SsaFwd&) {
    if !s.ra_stored[v] || s.bare { return; }
    let l = ssa_loc(s, v, pos);
    if ssa_is_memory(l) { return; }
    ssa_move_fwd(s, a, SsaMove { from: l, to: LOC_SLOT + v, value: v, result: v, .. }, fwd);
}

fn ssa_emit_ops(
    s: Ssa&,
    a: X64Asm&,
    m: const wdec::Module&,
    b: i64,
    follow: i64,
    edges: const i64[:],
    inner: const i64[:],
    traps: X64Traps,
    func_lbls: const i64[:],
    stubs: ColdStubPool&,
    tbl_lbls: i64[>..]&,
    tbl_starts: i64[>..]&,
    tbl_lens: i64[>..]&,
    tbl_targets: i64[>..]&,
    fwd: SsaFwd&,
) -> i64 {
    let here = s.blocks[b];
    var next_move = ssa_lower_bound(inner, here.from << 24);
    let first_move = next_move;
    for i in here.from / 4..here.to / 4 {
        let c = s.ra_code[i];
        let pos = i * 4;
        while next_move < inner.len && inner[next_move] >> 24 < pos { next_move += 1; s.failed = true; }
        while next_move < inner.len && inner[next_move] >> 24 == pos { ssa_batch(s, s.ra_moves[inner[next_move] & 0xFFFFFF]); next_move += 1; }
        if s.ra_batch.len > 0 { ssa_run(s, a, fwd, pos); }
        if c.op == 0 { continue; }
        // Operands that have to be in certain places, with the moves out of registers that get lost.
        if (c.op == SO_RET && !here.pure_ret) || c.op == SO_CALL || c.clobber != 0 || c.xmm != 0 {
            while next_move < inner.len && inner[next_move] >> 24 == pos + 1 { ssa_batch(s, s.ra_moves[inner[next_move] & 0xFFFFFF]); next_move += 1; }
            var pinned: u32 = 0;
            for u in c.uses..c.uses + c.uses_len {
                let x = s.ra_uses[u];
                let from = ssa_loc(s, x.value, pos);
                if x.fixed < 0 {
                    if ssa_is_gpr(from) { pinned |= (1 as u32) << (from as! u32); }
                    continue;
                }
                let to = x.fixed;
                s.ra_batch.push(SsaMove { pos: -1, from: from, to: to, value: x.value, result: x.value, .. });
            }
            let clob_free = if c.op == SO_RET { s.vol | s.pres } else if c.op == SO_CALL { c.clobber } else { 0 };
            if s.ra_batch.len > 0 { ssa_run(s, a, fwd, pos, clob_free, pinned); }
        }
        let v = c.value;
        if c.op == SO_ENTRY {}
        else if c.op == SO_JUMP {
            if s.bare {
                let t = ssa_target(s, here.s0);
                if t >= 0 && !s.blocks[t].bare && s.blocks[t].bare_ret < 0 { ssa_enter(s, a); s.bare = false; ssa_fwd_clear(fwd); }
            }
            ssa_edge_moves(s, a, edges, b * 2 + 1, fwd);
            if ssa_label(s, here.s0, traps.unreachable) != ssa_follow(s, follow, traps.unreachable) { x64_jmp(a, ssa_label(s, here.s0, traps.unreachable)); }
        }
        else if c.op == SO_CAS {
            let x = s.values[v];
            let idx = ssa_index(s, x.a, pos + 1);
            let q = ssa_index(s, x.c, pos + 1) as! u8;
            ssa_mem(s, a, false, 0xF0, true, 0xB1, q, idx, x.scale, x.imm as! i64);
        }
        else if c.op == SO_CALL && s.values[v].scale == 1 {
            // The entries of a table come after the lengths of all tables.
            let call = s.values[v];
            if m.tables[call.c].ty.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, SSA_CALLEE, SSA_CALLEE); }
            x64_mov_rm(a, true, R10, R15, TABLE_BASE);
            x64_alu_rm(a, true, 0x3B, SSA_CALLEE, R10, call.c * 8);
            x64_jcc(a, CC_AE, traps.table_bounds);
            x64_rex(a, true, SSA_CALLEE, SSA_CALLEE, R10);
            a.code.push(0x8B);
            x64_modrm_sib_disp(a, SSA_CALLEE, R10, SSA_CALLEE, table_offset(m, call.c as i64) as! i32, 3);
            let ty = call.imm as! i64;
            if s.dispatch.len == 0 { s.dispatch.resize(m.subtypes.len, -1); }
            if s.dispatch[ty] < 0 { s.dispatch[ty] = x64_new_label(a); }
            x64_call(a, s.dispatch[ty]);
        }
        else if c.op == SO_CALL {
            let f = s.values[v].imm as i64;
            if s.labels[f] >= 0 { x64_call(a, s.labels[f]); }
            else {
                x64_call(a, func_lbls[f]);
                let ty = m.subtypes[wdec_func_type(m, f as! u32)];
                let delta = (ssa_width(m, ty.start1, ty.len1) - ssa_width(m, ty.start2, ty.len2)) * 8;
                if delta != 0 { x64_lea_disp(a, RSP, RSP, (0 - delta) as! i32); }
            }
        } else if c.op == SO_RET {
            ssa_leave(s, a);
            if c.tail >= 0 { x64_jmp(a, s.labels[c.tail]); } else { x64_ret(a); }
        }
        else if c.op == SO_TRAP { x64_jmp(a, traps.unreachable); }
        else if c.op == SO_BRANCH {
            let yes = ssa_label(s, here.s0, traps.unreachable);
            let no = ssa_label(s, here.s1, traps.unreachable);
            let next = ssa_follow(s, follow, traps.unreachable);
            var last = here.cond;
            if s.values[last].op == SO_CONST {
                // Known only after the graph was made.
                let t = if s.values[last].imm as! u32 != 0 { yes } else { no };
                if t != next { x64_jmp(a, t); }
                continue;
            }
            var early = false; // whether the next block is also reached with the flags of an earlier part
            while s.values[last].folded && s.values[last].scale == 1 && (s.values[last].op == 0x71 || s.values[last].op == 0x72) {
                if (if s.values[last].op == 0x72 { yes } else { no }) == next { early = true; }
                ssa_emit_joined(s, a, s.values[last].a, pos, s.values[last].op == 0x72, yes, no, fwd);
                last = s.values[last].b;
            }
            let cc = ssa_condition(s, a, last, pos, fwd);
            if cc == 0xFE {
                x64_jcc(a, CC_P, no);
                x64_jcc(a, CC_NE, no);
                if yes != next { x64_jmp(a, yes); }
            } else if cc == 0xFD {
                x64_jcc(a, CC_P, yes);
                x64_jcc(a, CC_NE, yes);
                if no != next { x64_jmp(a, no); }
            } else if yes == next { if no != next { ssa_jcc(a, cc ^ 1, no); } }
            else if no != next && s.blocks[here.s1].freq > s.blocks[here.s0].freq {
                ssa_jcc(a, cc ^ 1, no);
                x64_jmp(a, yes);
            } else {
                ssa_jcc(a, cc, yes);
                if no != next { x64_jmp(a, no); }
            }
            if early { a.zero_end = -1; a.cmp_end = -1; }
        } else if c.op == SO_TABLE {
            var targets: i64[>..] = [];
            for k in 0..here.table_len { targets.push(ssa_label(s, s.table_pool[here.table + k], traps.unreachable)); }
            let n = targets.len - 1;
            let def_lbl = targets[n];
            var sparse = false;
            if n >= 128 {
                var runs: i64 = 1;
                var exceptions: i64 = 0;
                for k in 0..n {
                    if k > 0 && targets[k] != targets[k - 1] { runs += 1; }
                    if targets[k] != def_lbl { exceptions += 1; }
                    if min(runs, exceptions) > 16 { break; }
                }
                sparse = min(runs, exceptions) <= 16;
            }
            if sparse {
                x64_emit_br_table_pic(a, targets[..n], def_lbl, false, false, false, s.values[here.cond].zero);
            } else {
                let tbl_lbl = x64_new_label(a);
                if !here.table_checked {
                    x64_cmp_ri(a, false, RAX, n as! i32);
                    x64_jcc(a, CC_AE, def_lbl);
                }
                if !s.values[here.cond].zero && !here.table_zero { x64_mov_rr(a, false, RAX, RAX); }
                x64_lea_rip(a, RCX, 0, tbl_lbl);
                // lea rcx, [rcx + rax*4]; movsxd rdx, dword [rcx]; add rcx, rdx; jmp rcx
                a.code.append([0x48, 0x8D, 0x0C, 0x81, 0x48, 0x63, 0x11]);
                x64_add_rr(a, true, RCX, RDX);
                a.code.append([0xFF, 0xE1]);
                tbl_lbls.push(tbl_lbl);
                tbl_starts.push(tbl_targets.len);
                tbl_lens.push(n);
                for k in 0..n { tbl_targets.push(targets[k]); }
            }
        } else if c.op == SO_MOVI {
            let to = ssa_loc(s, v, pos + 2);
            if to > -10 { ssa_put_const(s, a, s.values[v].a, to); }
        }
        else if c.op == SO_LEA {
            let x = s.values[v];
            var p = ssa_index(s, x.a, pos);
            var q = ssa_index(s, x.b, pos);
            let d = ssa_result_gpr(s, v, pos);
            if x.scale == 0 && x.imm == 0 && p == d as i64 { x64_add_rr(a, x.c == 0, d, q as! u8); }
            else {
                // RBP and R13 as the base need an extra byte.
                if x.scale == 0 && x.imm == 0 && p & 7 == 5 { let t = p; p = q; q = t; }
                ssa_lea(a, x.c == 0, d, p as! u8, q as! u8, x.scale, x.imm as! i32);
            }
        } else if c.op == SO_CHECK {
            let l = ssa_fwd_loc(s, fwd, s.values[v].a, pos);
            if a.free_r13_r14 || a.free_r13 {
                if ssa_is_gpr(l) { x64_alu_rm(a, true, 0x3B, l as! u8, R15, a.mem0_len_slot); }
                else { s.failed = true; }
            } else {
                if ssa_is_gpr(l) { x64_cmp_rr(a, true, l as! u8, R13); }
                else if ssa_is_memory(l) { x64_alu_rm(a, true, 0x39, R13, RSP, ssa_offset(s, l)); }
                else { s.failed = true; }
            }
            x64_jcc(a, if s.values[c.value].scale == 1 { CC_A } else { CC_AE }, traps.bounds);
        } else if c.op == SO_COPY { ssa_emit_copy(s, a, v, pos); }
        else if c.op == SO_CLEAR { ssa_emit_clear(s, a, v, pos); }
        else if ssa_loads(c.op) { ssa_emit_load(s, a, v, pos); }
        else if ssa_stores(c.op) { ssa_emit_store(s, a, v, pos); }
        else if ssa_lane_loads(c.op) { ssa_emit_lane_load(s, a, v, pos); }
        else if c.op == SO_BORROW {
            let x = s.values[v];
            let wide = x.imm == 63;
            let d = ssa_result_gpr(s, v, pos);
            if x.scale == 2 {
                ssa_to_reg(s, a, wide, d, ssa_fwd_loc(s, fwd, x.a, pos));
                x64_alu_ri(a, wide, 0, d, 1); // add d, 1 (CF=1 iff wrapped to 0)
                x64_rex(a, wide, 0, 0, d); a.code.push(0x83); x64_modrm_reg(a, 2, d); a.code.push(0); // adc d, 0
            } else {
                let q = ssa_fwd_loc(s, fwd, x.b, pos);
                if ssa_is_gpr(q) { x64_rex(a, wide, 0, 0, q as! u8); a.code.append([0x0F, 0xBA]); x64_modrm_reg(a, 4, q as! u8); } // bt
                else if ssa_is_memory(q) { x64_rex(a, wide, 0, 0, RSP); a.code.append([0x0F, 0xBA]); x64_modrm_disp(a, 4, RSP, ssa_offset(s, q)); }
                else { s.failed = true; }
                a.code.push(x.imm as! u8);
                ssa_to_reg(s, a, wide, d, ssa_fwd_loc(s, fwd, x.a, pos)); // a mov, which leaves the flags alone
                x64_rex(a, wide, 0, 0, d); a.code.push(0x83); x64_modrm_reg(a, if x.scale == 1 { 2 } else { 3 }, d); a.code.push(0); // adc or sbb
            }
        }
        else if c.op == SO_SWAP {
            let x = s.values[v];
            let d = ssa_result_gpr(s, v, pos);
            if s.values[x.a].folded {
                let l = s.values[x.a];
                ssa_mem(s, a, !x.zero, 0, true, 0x38, d, ssa_index(s, l.a, pos), l.scale, l.b, 0xF0); // movbe
            } else {
                ssa_to_reg(s, a, !x.zero, d, ssa_fwd_loc(s, fwd, x.a, pos));
                x64_rex(a, !x.zero, 0, 0, d); a.code.push(0x0F); a.code.push(0xC8 + (d & 7)); // bswap
            }
        } else if c.op == SO_SELECT { ssa_emit_select(s, a, v, pos, fwd); }
        else if c.op == SO_RECORD {
            let r = ssa_result_gpr(s, v, pos);
            let x = s.values[v];
            let start = (x.imm >> 32) as! i64;
            x64_mov_rodata_addr(a, r, ssa_table(a, s.tables[start..start + (x.imm & 0xFFFFFFFF) as! i64]));
            x64_alu_rr(a, true, 0x29, r, R12);
            if x.c != 0 { x64_alu_ri(a, true, 5, r, x.c); }
        }
        else if c.op == 0x3F { x64_mov_rm(a, true, ssa_result_gpr(s, v, pos), R15, 0); }
        else if c.op == 0x40 { stubs.mem_grow_used = true; x64_call(a, stubs.mem_grow_lbl); x64_mov_rr(a, s.memory64, RAX, RAX); }
        else if c.op == 0x23 {
            let base, disp = x64_global_address(a, s.values[v].imm as! i32);
            if s.values[v].ty == ST_INT { x64_mov_rm(a, !s.values[v].zero, ssa_result_gpr(s, v, pos), base, disp); }
            else { x64_movsd_rm(a, ssa_result_xmm(s, v, pos), base, disp); }
        } else if c.op == 0x24 {
            let x = s.values[v];
            let base, disp = x64_global_address(a, x.imm as! i32);
            if s.values[x.a].op == SO_CONST { x64_mov_mi32(a, true, base, disp, s.values[x.a].imm as! i32); }
            else if s.values[x.a].ty == ST_INT { x64_mov_mr(a, true, base, disp, ssa_index(s, x.a, pos) as! u8); }
            else { x64_movsd_mr(a, base, disp, ssa_xmm(s, x.a, pos)); }
        } else if c.op == 0xFC0A { stubs.memcpy_used = true; x64_call(a, stubs.memcpy_lbl); }
        else if c.op == 0xFC0B { stubs.memset_used = true; x64_call(a, stubs.memset_lbl); }
        else if ssa_compares(c.op) {
            let cc = ssa_flags(s, a, v, pos, fwd);
            let d = ssa_result_gpr(s, v, pos);
            if cc == 0xFE || cc == 0xFD {
                let done = x64_new_label(a);
                x64_mov_ri32(a, d, if cc == 0xFE { 0 } else { 1 });
                x64_jcc(a, CC_P, done);
                x64_setcc(a, if cc == 0xFE { CC_E } else { CC_NE }, d);
                x64_bind(a, done);
            } else {
                x64_setcc(a, cc, d);
                if !s.values[v].rough {
                    x64_movzx_r8(a, d, d);
                    ssa_zero_known(a, false, d, cc, false);
                }
            }
        } else if c.op >= 0x6A && c.op <= 0x78 || c.op >= 0x7C && c.op <= 0x8A { ssa_emit_binary(s, a, v, pos, traps, fwd); }
        else if c.op >= 0xFD00 { ssa_emit_simd(s, a, v, pos); }
        else if !ssa_emit_float(s, a, v, pos, traps) { ssa_emit_other(s, a, v, pos, fwd); }
        if c.op == SO_ENTRY || c.op == SO_JUMP || c.op == SO_BRANCH || c.op == SO_CHECK || c.op == 0x24 || (ssa_stores(c.op) && c.op < 0xFD58) {
            // Preserves all GPRs and stack slots.
        } else if c.op == SO_MOVI {
            let to = ssa_loc(s, v, pos + 2);
            if ssa_is_gpr(to) {
                ssa_fwd_set_reg(fwd, to, v, s.values[s.values[v].a].imm <= 0xFFFFFFFF);
            } else if ssa_is_memory(to) {
                let off = ssa_offset(s, to);
                for r in 0..16 { if fwd.slot[r] == off { fwd.slot[r] = -1; fwd.slot_wide[r] = false; } }
            }
        } else if c.clobber == 0 && c.defs_len <= 1 && (c.defs_len == 0 || s.ra_defs[c.defs].fixed == -1) && (
            c.op == SO_LEA || c.op == SO_BORROW || c.op == SO_SWAP || (ssa_loads(c.op) && c.op <= 0xFD00) || c.op == 0x23 || ssa_compares(c.op)
            || ((c.op >= 0x6A && c.op <= 0x78 && !(c.op >= 0x6D && c.op <= 0x70))
                || (c.op >= 0x7C && c.op <= 0x8A && !(c.op >= 0x7F && c.op <= 0x82)))
            || c.op == 0xA7 || c.op == 0xAC || (c.op >= 0xC0 && c.op <= 0xC3)
            || (c.op >= 0x67 && c.op <= 0x69) || (c.op >= 0x79 && c.op <= 0x7B)
            || c.op == 0xB6 || c.op == 0xBB || c.op == 0xBC || c.op == 0xBD || c.op == 0xBE || c.op == 0xBF
        ) {
            if c.defs_len == 1 && s.values[v].ty == ST_INT {
                let d = ssa_loc(s, v, pos + 2);
                if ssa_is_gpr(d) {
                    if ssa_compares(c.op) && s.values[v].rough { ssa_fwd_set_reg(fwd, d, -1, false); }
                    else { ssa_fwd_set_reg(fwd, d, v, s.values[v].zero); }
                } else if c.op == SO_CALL && (s.values[v].scale == 1 || s.labels[s.values[v].imm as i64] >= 0) {
            // Fast calls preserve callee-saved GPRs and never touch caller spill slots (>= ra_out_bytes).
            var kill: u32 = s.vol;
            if s.values[v].scale == 0 {
                let cf = s.values[v].imm as i64;
                if cf < s.call_clobbers.len { kill = s.call_clobbers[cf]; }
            }
            for d in c.defs..c.defs + c.defs_len {
                let fx = s.ra_defs[d].fixed;
                if fx >= 0 && fx < 16 { kill |= (1 as u32) << (fx as! u32); }
            }
            for r in 0..16 {
                if ((kill >> (r as u32)) & 1) != 0 {
                    ssa_fwd_set_reg(fwd, r, -1, false);
                } else if fwd.slot[r] >= 0 && (fwd.slot[r] as i64) < s.ra_out_bytes {
                    fwd.slot[r] = -1;
                    fwd.zero[r] = false;
                    fwd.slot_wide[r] = false;
                }
            }
            for d in c.defs..c.defs + c.defs_len {
                let dx = s.ra_defs[d];
                if dx.fixed >= 0 && dx.fixed < 16 && s.values[dx.value].ty == ST_INT {
                    ssa_fwd_set_reg(fwd, dx.fixed, dx.value, s.values[dx.value].zero);
                }
            }
        } else { ssa_fwd_clear(fwd); }
            }
        } else if c.op == SO_CALL && (s.values[v].scale == 1 || s.labels[s.values[v].imm as i64] >= 0) {
            // Fast calls preserve callee-saved GPRs and never touch caller spill slots (>= ra_out_bytes).
            var kill: u32 = s.vol;
            if s.values[v].scale == 0 {
                let cf = s.values[v].imm as i64;
                if cf < s.call_clobbers.len { kill = s.call_clobbers[cf]; }
            }
            for d in c.defs..c.defs + c.defs_len {
                let fx = s.ra_defs[d].fixed;
                if fx >= 0 && fx < 16 { kill |= (1 as u32) << (fx as! u32); }
            }
            for r in 0..16 {
                if ((kill >> (r as u32)) & 1) != 0 {
                    ssa_fwd_set_reg(fwd, r, -1, false);
                } else if fwd.slot[r] >= 0 && (fwd.slot[r] as i64) < s.ra_out_bytes {
                    fwd.slot[r] = -1;
                    fwd.zero[r] = false;
                    fwd.slot_wide[r] = false;
                }
            }
            for d in c.defs..c.defs + c.defs_len {
                let dx = s.ra_defs[d];
                if dx.fixed >= 0 && dx.fixed < 16 && s.values[dx.value].ty == ST_INT {
                    ssa_fwd_set_reg(fwd, dx.fixed, dx.value, s.values[dx.value].zero);
                }
            }
        } else { ssa_fwd_clear(fwd); }
        // Results that arrive in certain places.
        if c.defs_len > 0 {
            for d in c.defs..c.defs + c.defs_len {
                let x = s.ra_defs[d];
                if x.fixed == -1 { continue; }
                s.ra_batch.push(SsaMove { pos: -1, from: x.fixed, to: ssa_loc(s, x.value, pos + 2), value: x.value, result: x.value, .. });
            }
            if s.ra_batch.len > 0 { ssa_run(s, a, fwd, pos + 2); }
            for d in c.defs..c.defs + c.defs_len {
                let x = s.ra_defs[d];
                if c.op == SO_ENTRY && x.fixed == -1 { continue; }
                ssa_keep(s, a, x.value, pos + 2, fwd);
            }
        }
    }
    return next_move - first_move;
}

fn ssa_emit(s: Ssa&, a: X64Asm&, m: const wdec::Module&, params: i64, traps: X64Traps, func_lbls: const i64[:], stubs: ColdStubPool&) {
    let blocks = s.ra_layout[..];
    var edges: i64[>..] = [];
    for x, i in s.ra_edges { edges.push(x.pos << 32 | i); }
    edges.sort();
    var inner: i64[>..] = [];
    for x, i in s.ra_moves { inner.push(x.pos << 24 | i); }
    inner.sort();
    for b in blocks { s.blocks[b].moves = -1; s.blocks[b].label = x64_new_label(a); }
    for x in s.ra_edges { if !(s.ra_stored[x.result] && x.value == x.result && x.to == LOC_SLOT + x.value) { s.blocks[x.pos >> 1].moves = 1; } }
    // So does a block that has to store its phis.
    for v in 0..s.values.len { if s.ra_stored[v] && s.values[v].op == SO_PHI { s.blocks[s.values[v].bb].moves = 1; } }
    // A block that counts needs its place in the code.
    if x64_count_path.len > 0 { for b in blocks { s.blocks[b].moves = 1; } }
    var layout: i64[>..] = [];
    for b in blocks { if ssa_target(s, b) == b { layout.push(b); } }
    // Registers that a call through the stack convention may change have to be saved as well.
    for c in s.ra_code { s.ra_used |= c.clobber & s.pres; }
    var pushes: i64 = 0;
    for r in SSA_SAVES { if s.ra_used >> (r as u32) & 1 != 0 { pushes += 1; } }
    ssa_slots(s, pushes, params);
    s.ra_checked = false;
    if s.stack_trap >= 0 {
        s.ra_checked = s.ra_frame > 4096;
        for c in s.ra_code { if c.op == SO_CALL { s.ra_checked = true; break; } }
    }
    ssa_find_bare(s, layout);
    s.ra_enter_vals.clear();
    s.ra_enter_regs.clear();
    if s.blocks[layout[0]].bare && s.ra_frame > 0 {
        var bare_edge_writes: u32 = 0;
        for x in s.ra_edges {
            if (x.pos & 1) == 1 && s.blocks[x.pos >> 1].bare && x.to >= 0 && x.to < 16 {
                bare_edge_writes |= (1 as u32) << (x.to as! u32);
            }
        }
        for v in 0..s.values.len {
            if s.values[v].bb != 0 || s.ra_stored[v] || !s.ra_slotted[v] || s.values[v].op == SO_MOVI || s.values[v].ty != ST_INT { continue; }
            if s.ra_out_cost[v] <= s.ra_frame_freq * 1.5 { continue; }
            let i0 = s.ra_first[v];
            if i0 < 0 { continue; }
            let r = s.ra_intervals[i0].reg;
            if r < 0 || r >= 16 || (bare_edge_writes >> (r as! u32)) & 1 != 0 { continue; }
            var ok = true;
            var iv = s.ra_intervals[i0].next;
            while iv >= 0 && ok {
                let x = s.ra_intervals[iv];
                if x.reg != r {
                    var sp = x.span;
                    while sp >= 0 {
                        let lo_b = ssa_block_at(s, s.ra_spans[sp].lo);
                        let hi_b = ssa_block_at(s, s.ra_spans[sp].hi - 1);
                        if s.blocks[lo_b].bare || s.blocks[hi_b].bare { ok = false; break; }
                        sp = s.ra_spans[sp].next;
                    }
                }
                iv = x.next;
            }
            if ok {
                // Also verify no bare->framed edge enters a block where v was already dead and r was reused by another value.
                for b in layout {
                    if !s.blocks[b].bare { continue; }
                    for k in 0..ssa_succ_count(s, b) {
                        let t = ssa_target(s, ssa_succ(s, b, k));
                        if t >= 0 && !s.blocks[t].bare && s.blocks[t].bare_ret < 0 {
                            if ssa_loc(s, v, s.blocks[b].to - 1) != r { ok = false; break; }
                        }
                    }
                    if !ok { break; }
                }
            }
            if ok {
                s.ra_stored[v] = true;
                s.ra_enter_vals.push(v);
                s.ra_enter_regs.push(r as i64);
            }
        }
    }
    let usual = ssa_chain(s, layout);
    s.split = -1;
    for b in layout {
        if b >= 2 * s.blocks.len { s.blocks[b - 2 * s.blocks.len].bare_ret = x64_new_label(a); }
        else if b >= s.blocks.len { s.blocks[b - s.blocks.len].entry = x64_new_label(a); }
    }
    if !s.blocks[layout[0]].bare { ssa_enter(s, a); }
    s.bare = false;
    var tbl_lbls: i64[>..] = [];
    var tbl_starts: i64[>..] = [];
    var tbl_lens: i64[>..] = [];
    var tbl_targets: i64[>..] = [];
    var moved: i64 = 0;        // in all of them
    var fwd = SsaFwd {};
    for at, bi in layout {
        let b = at % s.blocks.len;
        let here = s.blocks[b];
        if bi == usual {
            s.split = x64_new_label(a);
            x64_bind(a, s.split);
            a.zero_end = -1;
            a.cmp_end = -1;
        }
        let beside = if bi + 1 < layout.len && bi + 1 != usual { layout[bi + 1] } else { -1 };
        if at >= 2 * s.blocks.len {
            s.bare = true;
            x64_bind(a, here.bare_ret);
            ssa_fwd_clear(fwd);
            a.last_push_end = -1;
            if x64_count_path.len > 0 && here.first >= 0 { x64_count_block(a, s.ranges[here.first].from); }
            let _ = ssa_emit_ops(s, a, m, b, -1, edges, inner, traps, func_lbls, stubs, tbl_lbls, tbl_starts, tbl_lens, tbl_targets, fwd);
            continue;
        }
        if at >= s.blocks.len {
            x64_bind(a, here.entry);
            ssa_enter(s, a);
            if beside != b { x64_jmp(a, here.label); }
            continue;
        }
        let follow = ssa_beside(s, here, beside);
        var only = if bi > 0 { here.only } else { -1 };
        while only >= 0 && only != layout[bi - 1] && ssa_target(s, only) == b { only = s.blocks[only].only; }
        let fwd_fall = bi > 0 && bi != usual && only == layout[bi - 1] && here.entry < 0 && here.bare_ret < 0
            && here.bare == s.blocks[only].bare && (s.blocks[only].term == SO_BRANCH || s.blocks[only].term == SO_JUMP)
            && x64_count_path.len == 0;
        let fall = fwd_fall && (a.zero_end == a.code.len || a.cmp_end == a.code.len);
        let prev_lbl = a.last_label_end;
        s.bare = here.bare;
        x64_bind(a, here.label);
        if fall {
            a.vec.end = -1;
            a.last_label_end = prev_lbl;
        }
        if !fwd_fall { ssa_fwd_clear(fwd); }
        a.last_push_end = -1;
        if x64_count_path.len > 0 && here.first >= 0 { x64_count_block(a, s.ranges[here.first].from); }
        ssa_edge_moves(s, a, edges, b * 2, fwd);
        var phi = here.phis;
        while phi >= 0 {
            if s.values[phi].live && s.values[phi].same < 0 { ssa_keep(s, a, phi, here.from, fwd); }
            phi = s.values[phi].next;
        }
        moved += ssa_emit_ops(s, a, m, b, follow, edges, inner, traps, func_lbls, stubs, tbl_lbls, tbl_starts, tbl_lens, tbl_targets, fwd);
    }
    if moved < inner.len { s.failed = true; }
    for ti in 0..tbl_lbls.len {
        x64_bind(a, tbl_lbls[ti]);
        let st = tbl_starts[ti];
        let ln = tbl_lens[ti];
        for k in 0..ln {
            a.fixups.push(X64Fixup { pos: a.code.len, label: tbl_targets[st + k], kind: 4 });
            a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
        }
    }
    s.bare = false;
}

// The block that code falls into: the next one in the layout unless it stands there in another form.
fn ssa_beside(s: const Ssa&, here: SsaBlock, next: i64) -> i64 {
    if next < 0 { return -1; }
    let form = next / s.blocks.len;
    let b = next % s.blocks.len;
    if !here.bare { return if form == 0 { b } else { -1 }; }
    if s.blocks[b].bare_ret >= 0 { return if form == 2 { b } else { -1 }; }
    // A plain jump makes the frame before it.
    if s.blocks[b].entry >= 0 { return if (form == 1) == (here.term != SO_JUMP) { b } else { -1 }; }
    return b;
}

fn ssa_follow(s: const Ssa&, b: i64, trap: i64) -> i64 { return if b >= 0 { ssa_label(s, b, trap) } else { -1 }; }

// Compiles one function to its register entry. False if it is left to the other generator.
fn ssa_compile(s: Ssa&, a: X64Asm&, m: const wdec::Module&, body: i64, traps: X64Traps, func_lbls: const i64[:], stubs: ColdStubPool&) -> bool {
    let f = (m.imported_funcs as i64) + body;
    let ty = m.subtypes[m.functions[body]];
    let b = m.bodies[body];
    if s.labels[f] < 0 || b.insns_len > SSA_MAX_INSNS { return false; }
    s.kinds.clear();
    s.failed = false;
    s.state = 0;
    s.body = body;
    s.results = ty.len2;
    s.locals = ty.len1 + b.locals_len;
    s.places.clear();
    let arg_regs: i64 = if f < s.wide_args.len && s.wide_args[f] { if s.six_abi { 6 } else { 7 } } else { 5 };
    s.extra = ssa_places(m, ty, s.places, arg_regs);
    for p in 0..ty.len1 { s.kinds.push(ssa_kind(m.val_types[ty.start1 + p])); }
    for l in 0..b.locals_len { s.kinds.push(ssa_kind(m.local_types[b.locals_start + l])); }
    for k in s.kinds { if k == 9 { return false; } }
    s.rotate = true;
    while true {
        s.blocks.clear(); s.ranges.clear(); s.frames.clear(); s.table_pool.clear();
        if !ssa_graph(s, m) { return false; }
        ssa_weigh(s, m);
        if x64_count_path.len == 0 { ssa_thread(s, m); }
        if ssa_analyze(s) { ssa_counted(s, m); break; }
        // Copies can leave a loop with two ways in.
        if !s.rotate { return false; }
        s.rotate = false;
    }
    var size: i64 = 256;
    while size < b.insns_len { size *= 2; }
    var turns: i64 = if x64_entry_count > 0.0 { TURN_ROUNDS } else { 0 };
    var graph: SsaBlock[>..] = [];
    while true {
        graph.clear();
        if turns > 0 { graph.append(s.blocks); }
        s.values.clear(); s.wides.clear(); s.wides.push(0); s.list.clear(); s.args.clear(); s.stack.clear(); s.loads.clear(); s.load_pool.clear();
        s.state = 0;
        s.heads.clear();
        s.heads.resize(size, -1);
        ssa_clear_definitions(s, size * 2);
        ssa_fill(s, m, ty.len1);
        if s.failed { return false; }
        if turns == 0 { break; }
        turns -= 1;
        let made = s.values.len;
        if ssa_turn(s, m, graph) {
            if ssa_analyze(s) { ssa_counted(s, m); continue; }
            return false;
        }
        if s.values.len == made { break; }
        // The search made values that belong nowhere.
        s.blocks.clear();
        s.blocks.append(graph);
        turns = 0;
    }
    if s.failed { return false; }
    ssa_mark(s);
    ssa_views(s);
    if s.failed { return false; }
    ssa_sink(s);
    ssa_order_sums(s);
    ssa_find_tails(s, m);
    ssa_layout(s);
    ssa_calls_last(s);
    ssa_lower(s, m, ty.len1, a.isa);
    ssa_liveness(s);
    ssa_intervals(s);
    ssa_part(s);
    ssa_allocate(s);
    if s.failed || s.values.len > 1000000 { return false; }
    ssa_resolve(s);
    x64_align_entry(a);
    let code_start = a.code.len;
    let fixup_start = a.fixups.len;
    let label_start = a.labels.len;
    let ro_start = a.rodata.len;
    let relax = a.relax_branches;
    a.vex = a.isa >= 3;
    a.relax_branches = true;
    a.rx_fixup_start = fixup_start;
    a.rx_bounds_lbl = -1;
    a.rx_island_lbl = -1;
    x64_bind(a, s.labels[f]);
    s.ra_batch.clear();
    s.ra_emit_vol = 0;
    s.ra_emit_xmm = 0;
    a.zero_end = -1;
    a.cmp_end = -1;
    ssa_emit(s, a, m, ty.len1, traps, func_lbls, stubs);
    a.relax_branches = relax;
    a.vex = false;
    if s.failed {
        // Constants that it added stay, because later functions may look for them.
        a.code.resize(code_start, 0);
        a.fixups.resize(fixup_start, X64Fixup {});
        a.labels.resize(label_start, -1);
        // The other generator uses the numbers of these labels again.
        for label, ty in s.dispatch { if label >= label_start { s.dispatch[ty] = -1; } }
        a.last_push_end = -1;
        a.last_label_end = -1;
        a.zero_end = -1;
        a.cmp_end = -1;
        a.vec.end = -1;
        return false;
    }
    if f < s.call_clobbers.len {
        var clob: u32 = s.ra_emit_vol;
        var xm: u16 = s.ra_emit_xmm;
        for iv, idx in s.ra_intervals {
            let val = s.values[iv.value];
            if val.op == SO_PARAM && idx == s.ra_first[iv.value] && iv.reg == s.places[val.imm as! i64] {
                continue;
            }
            if iv.reg >= 0 && iv.reg < 16 { clob |= (1 as u32) << (iv.reg as! u32); }
            else if iv.reg >= LOC_XMM && iv.reg < LOC_XMM + SSA_XMM_COUNT { xm |= (1 as u16) << ((iv.reg - LOC_XMM) as! u32); }
        }
        for c in s.ra_code {
            if c.op == 0 { continue; }
            if c.op == SO_CALL && s.values[c.value].scale == 0 {
                let cf = s.values[c.value].imm as i64;
                if s.labels[cf] >= 0 && cf < s.call_clobbers.len {
                    clob |= s.call_clobbers[cf];
                    xm |= s.call_xmm[cf];
                } else {
                    clob |= s.vol;
                    xm = SSA_XMM_ALL;
                }
            } else {
                clob |= c.clobber;
                xm |= c.xmm;
            }
            if c.op == SO_RET && c.tail >= 0 {
                let tf = c.tail as i64;
                if tf < s.call_clobbers.len {
                    clob |= s.call_clobbers[tf];
                    xm |= s.call_xmm[tf];
                } else {
                    clob |= s.vol;
                    xm = SSA_XMM_ALL;
                }
            }
            if c.op != SO_ENTRY {
                for d in c.defs..c.defs + c.defs_len {
                    let fx = s.ra_defs[d].fixed;
                    if fx >= 0 && fx < 16 { clob |= (1 as u32) << (fx as! u32); }
                    else if fx >= LOC_XMM && fx < LOC_XMM + SSA_XMM_COUNT { xm |= (1 as u16) << ((fx - LOC_XMM) as! u32); }
                }
            }
        }
        s.call_clobbers[f] = clob & s.vol;
        s.call_xmm[f] = xm & SSA_XMM_ALL;
    }
    a.rx_split = if s.split >= 0 { a.labels[s.split] } else { -1 };
    x64_relax_branches(a, code_start, fixup_start, label_start);
    a.rx_split = -1;
    return true;
}

// Finds the functions that may change memory or globals.
fn ssa_find_writes(s: Ssa&, m: const wdec::Module&) {
    let total = (m.imported_funcs as i64) + m.bodies.len;
    s.writes.clear();
    s.writes.resize(total, false);
    s.writes_mem.clear();
    s.writes_mem.resize(total, false);
    s.writes_gmask.clear();
    s.writes_gmask.resize(total, 0);
    s.writes_ghi.clear();
    s.writes_ghi.resize(total, false);
    for f in 0..m.imported_funcs as i64 {
        s.writes[f] = true;
        s.writes_mem[f] = true;
        s.writes_gmask[f] = ~(0 as u64);
        s.writes_ghi[f] = true;
    }
    var from: i64[>..] = [];
    var to: i64[>..] = [];
    for body, i in m.bodies {
        let f = (m.imported_funcs as i64) + i;
        for ip in body.insns_start..body.insns_start + body.insns_len {
            let op = m.insns[ip].opcode;
            if op == 0x10 { from.push(f); to.push(m.insns[ip].a as i64); }
            else if op == 0x24 {
                s.writes[f] = true;
                let g = m.insns[ip].a as i64;
                if g < 64 { s.writes_gmask[f] |= (1 as u64) << (g as u32); }
                else { s.writes_ghi[f] = true; }
            } else if op == 0x11 || op == 0x12 || op == 0x13 || op == 0x14 || op == 0x15 {
                s.writes[f] = true;
                s.writes_mem[f] = true;
                s.writes_gmask[f] = ~(0 as u64);
                s.writes_ghi[f] = true;
            } else if op >= 0x36 && op <= 0x3E || op == 0x40
                || op >= 0xFC08 && op < 0xFD00 || op == 0xFD0B || op >= 0xFD58 && op <= 0xFD5B || op >= 0xFE00 {
                s.writes[f] = true;
                s.writes_mem[f] = true;
            }
        }
    }
    var changed = true;
    while changed {
        changed = false;
        var k = from.len - 1;
        while k >= 0 {
            let u = from[k];
            let v = to[k];
            if s.writes[v] && !s.writes[u] { s.writes[u] = true; changed = true; }
            if s.writes_mem[v] && !s.writes_mem[u] { s.writes_mem[u] = true; changed = true; }
            let next_gm = s.writes_gmask[u] | s.writes_gmask[v];
            if next_gm != s.writes_gmask[u] { s.writes_gmask[u] = next_gm; changed = true; }
            if s.writes_ghi[v] && !s.writes_ghi[u] { s.writes_ghi[u] = true; changed = true; }
            k -= 1;
        }
    }
}

const SSA_LIBRARY_RESULTS: i64 = 64; // also the most parameters

// Gives every function that can pass everything in registers and stack words an entry for that.
fn ssa_prepare(s: Ssa&, a: X64Asm&, m: const wdec::Module&, fast_lbls: const i64[:]) {
    s.labels.clear();
    s.labels.append(fast_lbls);
    let limit = if s.library || s.wide_abi { SSA_LIBRARY_RESULTS } else if s.six_abi { 6 } else { 5 };
    for body, i in m.bodies {
        let f = (m.imported_funcs as i64) + i;
        let ty = m.subtypes[m.functions[i]];
        if !ssa_signature(m, ty, limit) { s.labels[f] = -1; }
        else if s.labels[f] < 0 && (s.library || ty.len2 > 2 || (f < s.wide_args.len && s.wide_args[f])) { s.labels[f] = x64_new_label(a); }
    }
}

fn ssa_start_module(s: Ssa&, a: const X64Asm&, m: const wdec::Module&, stack_trap: i64, library: bool) {
    s.far = if a.view > 0x7FFFFFFF { a.view } else { 0 };
    s.memory64 = m.memories[0].index_type == wtype::IndexType.I64;
    s.library = library;
    s.exact = library && !a.implicit_guards;
    // A load never stops the program itself where a check comes before it.
    s.guarded = !a.trusted64 && !s.exact;
    s.checks = s.memory64 && !a.trusted64;
    s.isa = a.isa;
    s.least = m.memories[0].limits.min << m.memories[0].page_size_log2;
    s.stack_trap = stack_trap;
    s.cas_func = -1;
    if a.trusted64 {
        var imp_f: i64 = 0;
        for imp in m.imports {
            if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
            if wdec::mod_slice(m, imp.module_span) == "env" && wdec::mod_slice(m, imp.name_span) == "wt_word_cas" {
                let st = m.subtypes[imp.type_idx];
                if st.len1 == 4 && st.len2 == 1 { s.cas_func = imp_f; }
                break;
            }
            imp_f += 1;
        }
    }
    // With R13 and R14 free, both generators treat R10 and RSI as volatile (7 vol / 6 pres).
    // With only R13 free, treat RSI as volatile and keep R10+R13 preserved (6 vol / 6 pres).
    let wide = library || a.free_r13_r14;
    let six = !wide && a.free_r13;
    s.wide_abi = wide;
    s.six_abi = six;
    s.vol = if wide { SSA_LIBRARY_VOLATILE } else if six { SSA_SIX_VOLATILE } else { SSA_VOLATILE };
    s.pres = if wide {
        if library || a.free_r13_r14 || (a.free_r14 && a.view == 0) { SSA_LIBRARY_PRESERVED }
        else { SSA_LIBRARY_PRESERVED & ~0x4000 }
    } else if six { SSA_SIX_PRESERVED }
    else if a.free_r14 && a.view == 0 { SSA_PRESERVED | 0x4000 }
    else { SSA_PRESERVED };
}

// Whether the generator can compile functions of this module at all. The rest depends on each function.
fn ssa_program(a: const X64Asm&, m: const wdec::Module&) -> bool {
    return a.native_program && (a.trusted64 || a.implicit_guards || a.implicit_guards64) && !a.exceptions && !a.native_gc && !a.baseline && !a.small
        && !a.recording_layout && !a.splitting && !a.outlining && !a.windows_abi && m.memories.len == 1 && m.imported_memories == 0 && m.tags.len == 0;
}

// For one function of a program whose other functions are not decoded. It has a register entry in labels.
fn ssa_body(s: Ssa&, a: X64Asm&, m: const wdec::Module&, bi: i64, func_lbls: const i64[:], fast_lbls: const i64[:], traps: X64Traps, stubs: ColdStubPool&, stack_trap: i64 = -1, library: bool = false, dispatch: const i64[:] = []) -> bool {
    if s.writes.len == 0 {
        ssa_start_module(s, a, m, stack_trap, library);
        s.dispatch.append(dispatch);
        s.writes.resize(func_lbls.len, true);
        s.writes_mem.resize(func_lbls.len, true);
        s.writes_gmask.resize(func_lbls.len, ~(0 as u64));
        s.writes_ghi.resize(func_lbls.len, true);
        s.labels.append(fast_lbls);
        for t, i in m.functions {
            if !ssa_signature(m, m.subtypes[t], if library { SSA_LIBRARY_RESULTS } else { 5 }) { s.labels[(m.imported_funcs as i64) + i] = -1; }
        }
    }
    if !ssa_compile(s, a, m, bi, traps, func_lbls, stubs) { return false; }
    let f = (m.imported_funcs as i64) + bi;
    ssa_stack_entry(s.labels[..], a, m, f, func_lbls[f], s.library);
    return true;
}

// Iterative DFS postorder over direct calls (0x10) so callees compile before callers.
fn ssa_postorder(m: const wdec::Module&, skip: const bool[:], leave: const bool[:], canon: const i32[:], post: i64[>..]&) {
    let n = m.bodies.len;
    let imp = m.imported_funcs as i64;
    var head: i64[>..] = [];
    head.resize(n + 1, 0);
    for bi in 0..n {
        if skip[bi] || leave[bi] { continue; }
        let b = m.bodies[bi];
        var cnt: i64 = 0;
        for ip in b.insns_start..b.insns_start + b.insns_len {
            if m.insns[ip].opcode == 0x10 {
                var callee = (m.insns[ip].a as i64) - imp;
                if callee >= 0 && callee < n {
                    if canon.len == n && canon[callee] >= 0 { callee = canon[callee] as i64; }
                    if callee != bi && !skip[callee] && !leave[callee] { cnt += 1; }
                }
            }
        }
        head[bi + 1] = cnt;
    }
    for bi in 0..n { head[bi + 1] += head[bi]; }
    var edges: i64[>..] = [];
    edges.resize(head[n], 0);
    var cur: i64[>..] = [];
    cur.append(head[..n]);
    for bi in 0..n {
        if skip[bi] || leave[bi] { continue; }
        let b = m.bodies[bi];
        for ip in b.insns_start..b.insns_start + b.insns_len {
            if m.insns[ip].opcode == 0x10 {
                var callee = (m.insns[ip].a as i64) - imp;
                if callee >= 0 && callee < n {
                    if canon.len == n && canon[callee] >= 0 { callee = canon[callee] as i64; }
                    if callee != bi && !skip[callee] && !leave[callee] {
                        edges[cur[bi]] = callee;
                        cur[bi] += 1;
                    }
                }
            }
        }
    }
    var state: u8[>..] = [];
    state.resize(n, 0);
    var stk_node: i64[>..] = [];
    var stk_pos: i64[>..] = [];
    post.clear();
    for root in 0..n {
        if state[root] != 0 || skip[root] || leave[root] { continue; }
        state[root] = 1;
        stk_node.push(root);
        stk_pos.push(head[root]);
        while stk_node.len > 0 {
            let top = stk_node.len - 1;
            let u = stk_node[top];
            var p = stk_pos[top];
            let hi = head[u + 1];
            while p < hi && state[edges[p]] != 0 { p += 1; }
            if p < hi {
                let v = edges[p];
                stk_pos[top] = p + 1;
                state[v] = 1;
                stk_node.push(v);
                stk_pos.push(head[v]);
            } else {
                stk_node.pop();
                stk_pos.pop();
                state[u] = 2;
                post.push(u);
            }
        }
    }
}

// Compile the functions that this generator can handle. All of them go before the other generator starts, so that the
// arrays of the two are never open together: each array reserves its own part of the address space. A function whose skip
// is set has no code of its own, and one whose leave is set gets its code from the other generator.
fn ssa_bodies(a: X64Asm&, m: const wdec::Module&, skip: const bool[:], leave: const bool[:], fast_lbls: const i64[:], func_lbls: const i64[:],
              traps: X64Traps, stubs: ColdStubPool&, stack_trap: i64, library: bool, labels: i64[>..]&, done: bool[>..]&, dispatch: i64[>..]&, wide_args: const bool[:] = [], canon: const i32[:] = []) {
    var s = Ssa {};
    ssa_start_module(s, a, m, stack_trap, library);
    s.wide_args.append(wide_args);
    ssa_find_writes(s, m);
    ssa_prepare(s, a, m, fast_lbls);
    let imp = m.imported_funcs as i64;
    let total_funcs = imp + m.bodies.len;
    s.call_clobbers.resize(total_funcs, s.vol);
    s.call_xmm.resize(total_funcs, SSA_XMM_ALL);
    var alias_head: i64[>..] = [];
    var alias_list: i64[>..] = [];
    if canon.len == m.bodies.len {
        alias_head.resize(m.bodies.len + 1, 0);
        for bi in 0..m.bodies.len {
            let c = canon[bi] as i64;
            if c >= 0 && c != bi { alias_head[c + 1] += 1; }
        }
        for bi in 0..m.bodies.len { alias_head[bi + 1] += alias_head[bi]; }
        alias_list.resize(alias_head[m.bodies.len], 0);
        var acur: i64[>..] = [];
        acur.append(alias_head[..m.bodies.len]);
        for bi in 0..m.bodies.len {
            let c = canon[bi] as i64;
            if c >= 0 && c != bi { alias_list[acur[c]] = bi; acur[c] += 1; }
        }
    }
    var post: i64[>..] = [];
    ssa_postorder(m, skip, leave, canon, post);
    done.resize(m.bodies.len, false);
    if x64_counts.len > 0 {
        // Compile in full postorder first so interprocedural call_clobbers and call_xmm
        // summaries fire across hotness bands, then pack functions in hotness order for
        // L1 iTLB, L2i, and startup page-fault locality.
        let base_code = a.code.len;
        let base_fixup = a.fixups.len;
        var f_cs: i64[>..] = []; f_cs.resize(m.bodies.len, -1);
        var f_ce: i64[>..] = []; f_ce.resize(m.bodies.len, -1);
        var f_fs: i64[>..] = []; f_fs.resize(m.bodies.len, -1);
        var f_fe: i64[>..] = []; f_fe.resize(m.bodies.len, -1);
        var f_ls: i64[>..] = []; f_ls.resize(m.bodies.len, -1);
        var f_le: i64[>..] = []; f_le.resize(m.bodies.len, -1);
        var f_sp: i64[>..] = []; f_sp.resize(m.bodies.len, -1);   // where the rare part starts
        for bi in post {
            let fs = a.fixups.len;
            let ls = a.labels.len;
            done[bi] = ssa_compile(s, a, m, bi, traps, func_lbls, stubs);
            if done[bi] {
                let f = imp + bi;
                f_cs[bi] = a.labels[s.labels[f]];
                f_ce[bi] = a.code.len;
                f_fs[bi] = fs;
                f_fe[bi] = a.fixups.len;
                f_ls[bi] = ls;
                f_le[bi] = a.labels.len;
                f_sp[bi] = if s.split >= 0 { a.labels[s.split] } else { a.code.len };
                if alias_head.len > 0 {
                    for k in alias_head[bi]..alias_head[bi + 1] {
                        let af = imp + alias_list[k];
                        s.call_clobbers[af] = s.call_clobbers[f];
                        s.call_xmm[af] = s.call_xmm[f];
                    }
                }
            }
        }
        var rank: i64[>..] = [];
        rank.resize(m.bodies.len, m.bodies.len);
        for bi, idx in post { rank[bi] = idx; }
        var order: i64[>..] = [];
        for bi in post {
            let b = m.bodies[bi];
            let lv = count_first(m, b.insns_start, b.insns_start + b.insns_len) as i64;
            order.push(((255 - lv) << 40) | (rank[bi] << 20) | bi);
        }
        sort(order[..]);
        var ran: f64[>..] = [];
        var rest = 0.0;
        for entry in order {
            let b = m.bodies[entry & 0xFFFFF];
            let x = count_ran(m, b.insns_start, b.insns_start + b.insns_len);
            ran.push(x);
            rest = rest + x;
        }
        // Moving a page of code costs every start half a millisecond, which a few percent of the time do not pay for.
        let rare = rest / 32.0;
        x64_hot_code = 0;
        var f_to: i64[>..] = []; f_to.resize(m.bodies.len, 0);      // how far the two parts move
        var f_rare: i64[>..] = []; f_rare.resize(m.bodies.len, 0);
        var new_code: u8[>..] = [];
        var new_fixups: X64Fixup[>..] = [];
        for entry, at in order {
            let bi = entry & 0xFFFFF;
            rest = rest - ran[at];
            if !done[bi] { continue; }
            if !a.baseline && !a.small {
                let rem = -(base_code + new_code.len) & 31;
                var left = rem;
                while left >= 8 { new_code.append("\x0f\x1f\x84\x00\x00\x00\x00\x00"); left -= 8; }
                while left > 0 { new_code.push(0x90); left -= 1; }
            }
            f_to[bi] = base_code + new_code.len - f_cs[bi];
            new_code.append(a.code[f_cs[bi]..f_sp[bi]]);
            if x64_hot_code == 0 && rest < rare { x64_hot_code = base_code + new_code.len; }
        }
        for entry in order {
            let bi = entry & 0xFFFFF;
            if !done[bi] { continue; }
            f_rare[bi] = base_code + new_code.len - f_sp[bi];
            new_code.append(a.code[f_sp[bi]..f_ce[bi]]);
        }
        for entry in order {
            let bi = entry & 0xFFFFF;
            if !done[bi] { continue; }
            let cs = f_cs[bi];
            let ce = f_ce[bi];
            let sp = f_sp[bi];
            for fi in f_fs[bi]..f_fe[bi] {
                var fx = a.fixups[fi];
                if fx.kind != 5 { fx.pos += if fx.pos < sp { f_to[bi] } else { f_rare[bi] }; }
                new_fixups.push(fx);
            }
            a.labels[s.labels[imp + bi]] += f_to[bi];
            for l in f_ls[bi]..f_le[bi] {
                let lp = a.labels[l];
                if lp >= cs && lp <= ce { a.labels[l] = lp + (if lp < sp || sp == ce { f_to[bi] } else { f_rare[bi] }); }
            }
        }
        a.code.resize(base_code, 0);
        a.code.append(new_code);
        a.fixups.resize(base_fixup, X64Fixup {});
        a.fixups.append(new_fixups);
        a.last_push_end = -1;
        a.last_label_end = -1;
        a.vec.end = -1;
    } else {
        for bi in post {
            done[bi] = ssa_compile(s, a, m, bi, traps, func_lbls, stubs);
            if done[bi] && alias_head.len > 0 {
                let f = imp + bi;
                for k in alias_head[bi]..alias_head[bi + 1] {
                    let af = imp + alias_list[k];
                    s.call_clobbers[af] = s.call_clobbers[f];
                    s.call_xmm[af] = s.call_xmm[f];
                }
            }
        }
    }
    labels.append(s.labels[..]);
    dispatch.append(s.dispatch[..]);
}

// Leaves the functions that run once in a while to the usual generator, which compiles faster: those without a loop that
// no loop calls either.
fn ssa_leave_cold(m: const wdec::Module&, leave: bool[>..]&) {
    var hot: bool[>..] = [];
    hot.resize(m.bodies.len, false);
    let imported = m.imported_funcs as! i64;
    for body, bi in m.bodies {
        var depth: i64 = 0;
        var inside: i64 = -1;
        for ip in body.insns_start..body.insns_start + body.insns_len {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x03 { hot[bi] = true; if inside < 0 { inside = depth; } }
            if op == 0x02 || op == 0x03 || op == 0x04 { depth += 1; }
            else if op == 0x0B { depth -= 1; if depth == inside { inside = -1; } }
            else if op == 0x10 && inside >= 0 && SSA_CALLED && ins.a as! i64 >= imported { hot[ins.a as! i64 - imported] = true; }
        }
    }
    for bi in 0..m.bodies.len { if !hot[bi] { leave[bi] = true; } }
}
const SSA_CALLED: bool = true;

// The stack entry of a function that has a register entry.
fn ssa_stack_entry(labels: const i64[:], a: X64Asm&, m: const wdec::Module&, f: i64, stack: i64, library: bool, arg_regs: i64 = 5) {
    let ty = m.subtypes[wdec_func_type(m, f as! u32)];
    var places: i64[>..] = [];
    let extra = ssa_places(m, ty, places, arg_regs);
    let width = ssa_width(m, ty.start1, ty.len1);
    let results = ssa_width(m, ty.start2, ty.len2);
    // Room for the results that do not fit into registers, below all places where they go in the end.
    let rest = ssa_rest(ty.len2);
    let room = if rest > 0 { rest + results } else { 0 };
    x64_bind(a, stack);
    a.last_push_end = -1;
    if room > 0 { x64_sub_ri(a, true, RSP, (room * 8) as! i32); }
    for place, k in places {
        if place >= 0 { continue; }
        let from = ((width - ssa_width(m, ty.start1, k + 1)) * 8 + 8 + (room - 1 - place) * 8) as! i32;
        if library && ssa_kind(m.val_types[ty.start1 + k]) == 4 { x64_mov_rm(a, false, RAX, RSP, from); x64_push(a, RAX); }
        else { x64_push_m(a, RSP, from); }
    }
    for place, k in places {
        let from = ((width - ssa_width(m, ty.start1, k + 1)) * 8 + 8 + (extra + room) * 8) as! i32;
        if place >= LOC_XMM { x64_movdqu_rm(a, (place - LOC_XMM) as! u8, RSP, from); }
        else if place >= 0 { x64_mov_rm(a, !library || ssa_kind(m.val_types[ty.start1 + k]) != 4, place as! u8, RSP, from); }
    }
    x64_call(a, labels[f]);
    if rest > 0 {
        x64_movsd_rm(a, 15, RSP, ((extra + room) * 8) as! i32);
        for k in 0..rest {
            x64_movsd_rm(a, 14, RSP, ((extra + k) * 8) as! i32);
            x64_movsd_mr(a, RSP, ((extra + room + width - SSA_RESULTS.len - k) * 8) as! i32, 14);
        }
        x64_lea_disp(a, RSP, RSP, ((extra + room + width - results) * 8) as! i32);
        for k in 0..SSA_RESULTS.len { x64_mov_mr(a, true, RSP, ((results - k) * 8) as! i32, SSA_RESULTS[k]); }
        x64_movsd_mr(a, RSP, 0, 15);
        x64_ret(a);
        return;
    }
    if extra > 0 { x64_add_ri(a, true, RSP, (extra * 8) as! i32); }
    // Results take the place of the arguments, below the return address.
    x64_movsd_rm(a, 15, RSP, 0);
    x64_lea_disp(a, RSP, RSP, ((width - results) * 8) as! i32);
    for k in 0..ty.len2 {
        let place = ssa_result_place(m, ty, k, 0);
        let to = ((results - ssa_width(m, ty.start2, k + 1)) * 8 + 8) as! i32;
        if place >= LOC_XMM { x64_movdqu_mr(a, RSP, to, (place - LOC_XMM) as! u8); } else { x64_mov_mr(a, true, RSP, to, place as! u8); }
    }
    x64_movsd_mr(a, RSP, 0, 15);
    x64_ret(a);
}

// Where calls through a table go: jumps to the register entry of the function in RSI, if it has the type.
fn ssa_dispatch(labels: const i64[:], referenced: const bool[:], a: X64Asm&, m: const wdec::Module&, ty: u32, trap: i64) {
    var matches: i64[>..] = [];
    for l, f in labels {
        let tid, ok = wdec::mod_func_type_idx(m, f as! u32);
        if l >= 0 && referenced[f] && ok && wval::defined_subtype(m, 0, tid, 0, ty) { matches.push(f); }
    }
    // References to functions start at one, and zero is null.
    let span = if matches.len == 0 { 0 } else { matches[matches.len - 1] - matches[0] + 1 };
    if matches.len < 6 || span > matches.len * 16 {
        x64_search_target(a, SSA_CALLEE, matches, labels, trap);
        return;
    }
    let first = matches[0];
    let table = x64_new_label(a);
    x64_sub_ri(a, true, SSA_CALLEE, (first + 1) as! i32);
    x64_cmp_ri(a, true, SSA_CALLEE, span as! i32);
    x64_jcc(a, CC_AE, trap);
    x64_lea_rip(a, R10, 0, table);
    x64_rex(a, true, R10, SSA_CALLEE, R10);
    a.code.push(0x8D);
    x64_modrm_sib_disp(a, R10, R10, SSA_CALLEE, 0, 2); // lea r10, [r10 + rsi*4]
    x64_rex(a, true, SSA_CALLEE, 0, R10);
    a.code.push(0x63);
    x64_modrm_disp(a, SSA_CALLEE, R10, 0);             // movsxd rsi, dword [r10]
    x64_add_rr(a, true, R10, SSA_CALLEE);
    a.code.append([0x41, 0xFF, 0xE2]);                 // jmp r10
    x64_bind(a, table);
    var next: i64 = 0;
    for k in 0..span {
        let hit = next < matches.len && matches[next] == first + k;
        a.fixups.push(X64Fixup { pos: a.code.len, label: if hit { labels[matches[next]] } else { trap }, kind: 4 });
        if hit { next += 1; }
        binary::write_i32le(a.code, 0);
    }
}

// A register entry for a function that the other generator compiled with only a stack entry.
fn ssa_register_entry(labels: const i64[:], a: X64Asm&, m: const wdec::Module&, f: i64, stack: i64, library: bool, abi_mode: i64 = 0, arg_regs: i64 = 5) {
    let ty = m.subtypes[wdec_func_type(m, f as! u32)];
    var places: i64[>..] = [];
    let extra = ssa_places(m, ty, places, arg_regs);
    x64_bind(a, labels[f]);
    a.last_push_end = -1;
    // The stack convention does not preserve these.
    let lost: const u8[:] = if library { SSA_LOST[3..5] } else if abi_mode == 2 { SSA_LOST_WIDE[..] } else if abi_mode == 1 { SSA_LOST_SIX[..] } else { SSA_LOST[..] };
    for r in lost { x64_push(a, r); }
    var pushed = lost.len * 8;
    for place in places {
        if place >= LOC_XMM {
            x64_sub_ri(a, true, RSP, 16);
            x64_movdqu_mr(a, RSP, 0, (place - LOC_XMM) as! u8);
            pushed += 16;
            continue;
        }
        if place >= 0 { x64_push(a, place as! u8); }
        else { x64_push_m(a, RSP, (pushed + 8 + (extra + place) * 8) as! i32); }
        pushed += 8;
    }
    x64_call(a, stack);
    var k = ty.len2 - 1;
    // Below the result on top are the others, the saved registers, the return address and the arguments.
    while k >= SSA_RESULTS.len {
        x64_pop(a, RAX);
        if ssa_kind(m.val_types[ty.start2 + k]) == 4 { x64_mov_rr(a, false, RAX, RAX); }
        x64_mov_mr(a, true, RSP, ((k + lost.len + 1 + extra + k - SSA_RESULTS.len) * 8) as! i32, RAX);
        k -= 1;
    }
    while k >= 0 {
        let place = ssa_result_place(m, ty, k, 0);
        if place >= LOC_XMM {
            x64_movdqu_rm(a, (place - LOC_XMM) as! u8, RSP, 0);
            x64_add_ri(a, true, RSP, 16);
        } else {
            x64_pop(a, place as! u8);
            if ssa_kind(m.val_types[ty.start2 + k]) == 4 { x64_mov_rr(a, false, place as! u8, place as! u8); }
        }
        k -= 1;
    }
    a.last_push_end = -1;
    k = lost.len - 1;
    while k >= 0 { x64_pop(a, lost[k]); k -= 1; }
    x64_ret(a);
}
