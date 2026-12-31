namespace waot;

import std;
import binary;
import decode.module;
import types.types;
import aot.x64_asm;
import aot.x64_vreg;

// Runtime-guarded 4-way PCLMULQDQ IEEE 802.3 CRC-32 loop accelerator.
//
// Leaves the original scalar loop completely intact. At the loop preheader,
// when HW_CAPS_SLOT bit 0 (PCLMULQDQ) is set, the remaining trip count is at
// least 129 bytes, all memory-0 accesses are in-bounds and non-wrapping, and
// the 1,024-byte lookup table in linear memory matches the IEEE 802.3 table
// byte-for-byte, we fold ((rem - 1) & ~63) bytes at 64 bytes/iteration and
// leave 1..64 tail bytes for the scalar loop so every temporary local and any
// trailing trap behaves identically to scalar execution.

struct Crc32Loop {
    cursor: u32 = 0,
    limit: u32 = 0,
    crc: u32 = 0,
    is64: bool = false,
    is_signed: bool = false,
    // 0 = constant ptr_imm, 1 = scalar local ptr_loc, 2 = v128 slice lane 0
    ptr_kind: u8 = 0,
    ptr_loc: u32 = 0,
    ptr_imm: u64 = 0,
    byte_off: u64 = 0,
    // 0 = constant tbl_imm, 1 = scalar local tbl_loc
    tbl_kind: u8 = 0,
    tbl_loc: u32 = 0,
    tbl_imm: u64 = 0,
    tbl_off: u64 = 0,
}

fn crc32_const_u64(ins: const wdec::Instruction&, is64: bool) -> u64, bool {
    if is64 && ins.opcode == 0x42 { return ins.u64_val, true; }
    if !is64 && ins.opcode == 0x41 { return ins.a as u64, true; }
    return 0, false;
}

fn crc32_skip_mul1(code: const wdec::Instruction[:], pos: i64&, is64: bool) {
    if pos + 1 < code.len {
        let c, ok = crc32_const_u64(code[pos], is64);
        let mop: u16 = if is64 { 0x7E } else { 0x6C };
        if ok && c == 1 && code[pos + 1].opcode == mop {
            pos += 2;
        }
    }
}

// Match a base operand: constant, scalar local, or (when is64) v128 extract_lane 0.
fn crc32_match_base(
    code: const wdec::Instruction[:],
    pos: i64&,
    offsets: const i32[:],
    is64: bool,
    allow_v128: bool,
    kind: u8&,
    loc: u32&,
    imm: u64&,
) -> bool {
    if pos >= code.len { return false; }
    let c, ok = crc32_const_u64(code[pos], is64);
    if ok {
        kind = 0;
        loc = 0;
        imm = c;
        pos += 1;
        return true;
    }
    if code[pos].opcode == 0x20 {
        let l = code[pos].a;
        if allow_v128 && is64 && pos + 1 < code.len
            && code[pos + 1].opcode == 0xFD1D && code[pos + 1].a == 0
            && vs_is_v128_local(offsets, l) {
            kind = 2;
            loc = l;
            imm = 0;
            pos += 2;
            return true;
        }
        if vs_is_scalar_local(offsets, l) {
            kind = 1;
            loc = l;
            imm = 0;
            pos += 1;
            return true;
        }
    }
    return false;
}

// Match `i32.load8_u mem=0 off=byte_off` from `base + cursor` (either order) or bare `cursor`.
fn crc32_match_byte_load(
    code: const wdec::Instruction[:],
    pos: i64&,
    offsets: const i32[:],
    cursor: u32,
    is64: bool,
    ptr_kind: u8&,
    ptr_loc: u32&,
    ptr_imm: u64&,
    byte_off: u64&,
) -> bool {
    let start = pos;
    let add_op: u16 = if is64 { 0x7C } else { 0x6A };
    // Try `cursor [* 1] + base` or bare `cursor`
    if pos < code.len && code[pos].opcode == 0x20 && code[pos].a == cursor {
        var p = pos + 1;
        crc32_skip_mul1(code, p, is64);
        if p < code.len && code[p].opcode == 0x2D && code[p].b == 0 && code[p].u64_val <= 0x7FFFFFFF {
            ptr_kind = 0;
            ptr_loc = 0;
            ptr_imm = 0;
            byte_off = code[p].u64_val;
            pos = p + 1;
            return true;
        }
        var bk: u8 = 0;
        var bl: u32 = 0;
        var bi: u64 = 0;
        if crc32_match_base(code, p, offsets, is64, true, bk, bl, bi)
            && p + 1 < code.len && code[p].opcode == add_op
            && code[p + 1].opcode == 0x2D && code[p + 1].b == 0 && code[p + 1].u64_val <= 0x7FFFFFFF {
            if bk != 1 || bl != cursor {
                ptr_kind = bk;
                ptr_loc = bl;
                ptr_imm = bi;
                byte_off = code[p + 1].u64_val;
                pos = p + 2;
                return true;
            }
        }
    }
    // Try `base + cursor [* 1]`
    var p2 = start;
    var bk2: u8 = 0;
    var bl2: u32 = 0;
    var bi2: u64 = 0;
    if crc32_match_base(code, p2, offsets, is64, true, bk2, bl2, bi2)
        && p2 < code.len && code[p2].opcode == 0x20 && code[p2].a == cursor {
        p2 += 1;
        crc32_skip_mul1(code, p2, is64);
        if p2 + 1 < code.len && code[p2].opcode == add_op
            && code[p2 + 1].opcode == 0x2D && code[p2 + 1].b == 0 && code[p2 + 1].u64_val <= 0x7FFFFFFF {
            if bk2 != 1 || bl2 != cursor {
                ptr_kind = bk2;
                ptr_loc = bl2;
                ptr_imm = bi2;
                byte_off = code[p2 + 1].u64_val;
                pos = p2 + 2;
                return true;
            }
        }
    }
    pos = start;
    return false;
}

// Match `(local.get crc [local.tee tmp]) & 0xFF` (either AND order).
fn crc32_match_crc_lo(
    code: const wdec::Instruction[:],
    pos: i64&,
    offsets: const i32[:],
    crc_loc: u32&,
    tee_loc: i32&,
) -> bool {
    let start = pos;
    if pos + 2 >= code.len { return false; }
    // Order 1: local.get crc; [local.tee t]; i32.const 255; i32.and
    if code[pos].opcode == 0x20 && vs_is_scalar_local(offsets, code[pos].a) {
        let c = code[pos].a;
        var p = pos + 1;
        var tl: i32 = -1;
        if p < code.len && code[p].opcode == 0x22 {
            tl = code[p].a as! i32;
            p += 1;
        }
        if p + 1 < code.len && code[p].opcode == 0x41 && code[p].a == 255 && code[p + 1].opcode == 0x71 {
            crc_loc = c;
            tee_loc = tl;
            pos = p + 2;
            return true;
        }
    }
    // Order 2: i32.const 255; local.get crc; [local.tee t]; i32.and
    if code[pos].opcode == 0x41 && code[pos].a == 255 && code[pos + 1].opcode == 0x20
        && vs_is_scalar_local(offsets, code[pos + 1].a) {
        let c = code[pos + 1].a;
        var p = pos + 2;
        var tl: i32 = -1;
        if p < code.len && code[p].opcode == 0x22 {
            tl = code[p].a as! i32;
            p += 1;
        }
        if p < code.len && code[p].opcode == 0x71 {
            crc_loc = c;
            tee_loc = tl;
            pos = p + 1;
            return true;
        }
    }
    pos = start;
    return false;
}

// Match `(crc & 0xFF) ^ byte` or `byte ^ (crc & 0xFF)`.
fn crc32_match_index(
    code: const wdec::Instruction[:],
    pos: i64&,
    offsets: const i32[:],
    cursor: u32,
    is64: bool,
    has_byte_tmp: bool,
    byte_tmp: u32,
    crc_loc: u32&,
    tee_loc: i32&,
    ptr_kind: u8&,
    ptr_loc: u32&,
    ptr_imm: u64&,
    byte_off: u64&,
) -> bool {
    let start = pos;
    // Order 1: (crc & 0xFF) ^ byte
    var p1 = start;
    var c1: u32 = 0;
    var t1: i32 = -1;
    if crc32_match_crc_lo(code, p1, offsets, c1, t1) {
        var matched_b = false;
        if has_byte_tmp {
            if p1 < code.len && code[p1].opcode == 0x20 && code[p1].a == byte_tmp {
                p1 += 1;
                matched_b = true;
            }
        } else {
            matched_b = crc32_match_byte_load(code, p1, offsets, cursor, is64, ptr_kind, ptr_loc, ptr_imm, byte_off);
        }
        if matched_b && p1 < code.len && code[p1].opcode == 0x73 {
            crc_loc = c1;
            tee_loc = t1;
            pos = p1 + 1;
            return true;
        }
    }
    // Order 2: byte ^ (crc & 0xFF)
    var p2 = start;
    var matched_b2 = false;
    var pk2 = ptr_kind;
    var pl2 = ptr_loc;
    var pi2 = ptr_imm;
    var bo2 = byte_off;
    if has_byte_tmp {
        if p2 < code.len && code[p2].opcode == 0x20 && code[p2].a == byte_tmp {
            p2 += 1;
            matched_b2 = true;
        }
    } else {
        matched_b2 = crc32_match_byte_load(code, p2, offsets, cursor, is64, pk2, pl2, pi2, bo2);
    }
    if matched_b2 {
        var c2: u32 = 0;
        var t2: i32 = -1;
        if crc32_match_crc_lo(code, p2, offsets, c2, t2) && p2 < code.len && code[p2].opcode == 0x73 {
            crc_loc = c2;
            tee_loc = t2;
            ptr_kind = pk2;
            ptr_loc = pl2;
            ptr_imm = pi2;
            byte_off = bo2;
            pos = p2 + 1;
            return true;
        }
    }
    pos = start;
    return false;
}

// Match `i32.load mem=0` of `tbl + ((idx as u64) << 2)` (tbl before or after idx, or offset-only).
fn crc32_match_tbl_load(
    code: const wdec::Instruction[:],
    pos: i64&,
    offsets: const i32[:],
    cursor: u32,
    is64: bool,
    has_byte_tmp: bool,
    byte_tmp: u32,
    crc_loc: u32&,
    tee_loc: i32&,
    ptr_kind: u8&,
    ptr_loc: u32&,
    ptr_imm: u64&,
    byte_off: u64&,
    tbl_kind: u8&,
    tbl_loc: u32&,
    tbl_imm: u64&,
    tbl_off: u64&,
) -> bool {
    let start = pos;
    let add_op: u16 = if is64 { 0x7C } else { 0x6A };
    let shl_op: u16 = if is64 { 0x86 } else { 0x74 };
    let mul_op: u16 = if is64 { 0x7E } else { 0x6C };

    // Form A: tbl_base first, then index, scale, add, i32.load
    var p = start;
    var tk: u8 = 0;
    var tl: u32 = 0;
    var ti: u64 = 0;
    if crc32_match_base(code, p, offsets, is64, false, tk, tl, ti) {
        var pk = ptr_kind;
        var pl = ptr_loc;
        var pi = ptr_imm;
        var bo = byte_off;
        var cl: u32 = 0;
        var teel: i32 = -1;
        if crc32_match_index(code, p, offsets, cursor, is64, has_byte_tmp, byte_tmp, cl, teel, pk, pl, pi, bo) {
            var ok_scale = true;
            if is64 {
                if p < code.len && code[p].opcode == 0xAD { p += 1; } else { ok_scale = false; }
            }
            if ok_scale && p + 1 < code.len {
                let sc, sok = crc32_const_u64(code[p], is64);
                if sok && ((sc == 2 && code[p + 1].opcode == shl_op) || (sc == 4 && code[p + 1].opcode == mul_op)) {
                    p += 2;
                } else { ok_scale = false; }
            } else { ok_scale = false; }
            if ok_scale && p + 1 < code.len && code[p].opcode == add_op
                && code[p + 1].opcode == 0x28 && code[p + 1].b == 0 && code[p + 1].u64_val <= 0x7FFFFFFF {
                crc_loc = cl;
                tee_loc = teel;
                ptr_kind = pk;
                ptr_loc = pl;
                ptr_imm = pi;
                byte_off = bo;
                tbl_kind = tk;
                tbl_loc = tl;
                tbl_imm = ti;
                tbl_off = code[p + 1].u64_val;
                pos = p + 2;
                return true;
            }
        }
    }

    // Form B: index, scale, [tbl_base, add], i32.load
    p = start;
    var pk2 = ptr_kind;
    var pl2 = ptr_loc;
    var pi2 = ptr_imm;
    var bo2 = byte_off;
    var cl2: u32 = 0;
    var teel2: i32 = -1;
    if crc32_match_index(code, p, offsets, cursor, is64, has_byte_tmp, byte_tmp, cl2, teel2, pk2, pl2, pi2, bo2) {
        var ok_scale = true;
        if is64 {
            if p < code.len && code[p].opcode == 0xAD { p += 1; } else { ok_scale = false; }
        }
        if ok_scale && p + 1 < code.len {
            let sc, sok = crc32_const_u64(code[p], is64);
            if sok && ((sc == 2 && code[p + 1].opcode == shl_op) || (sc == 4 && code[p + 1].opcode == mul_op)) {
                p += 2;
            } else { ok_scale = false; }
        } else { ok_scale = false; }
        if ok_scale {
            // Bare i32.load off=tbl_off
            if p < code.len && code[p].opcode == 0x28 && code[p].b == 0 && code[p].u64_val <= 0x7FFFFFFF {
                crc_loc = cl2;
                tee_loc = teel2;
                ptr_kind = pk2;
                ptr_loc = pl2;
                ptr_imm = pi2;
                byte_off = bo2;
                tbl_kind = 0;
                tbl_loc = 0;
                tbl_imm = 0;
                tbl_off = code[p].u64_val;
                pos = p + 1;
                return true;
            }
            var tk2: u8 = 0;
            var tl2: u32 = 0;
            var ti2: u64 = 0;
            if crc32_match_base(code, p, offsets, is64, false, tk2, tl2, ti2)
                && p + 1 < code.len && code[p].opcode == add_op
                && code[p + 1].opcode == 0x28 && code[p + 1].b == 0 && code[p + 1].u64_val <= 0x7FFFFFFF {
                crc_loc = cl2;
                tee_loc = teel2;
                ptr_kind = pk2;
                ptr_loc = pl2;
                ptr_imm = pi2;
                byte_off = bo2;
                tbl_kind = tk2;
                tbl_loc = tl2;
                tbl_imm = ti2;
                tbl_off = code[p + 1].u64_val;
                pos = p + 2;
                return true;
            }
        }
    }

    pos = start;
    return false;
}

// Match `local.get crc; (i32.const 8 | i64.const 8; i32.wrap_i64); i32.shr_u`.
fn crc32_match_shr8(code: const wdec::Instruction[:], pos: i64&, crc_loc: u32&) -> bool {
    if pos + 2 >= code.len || code[pos].opcode != 0x20 { return false; }
    let c = code[pos].a;
    if code[pos + 1].opcode == 0x41 && code[pos + 1].a == 8 && code[pos + 2].opcode == 0x76 {
        crc_loc = c;
        pos += 3;
        return true;
    }
    if pos + 3 < code.len && code[pos + 1].opcode == 0x42 && code[pos + 1].u64_val == 8
        && code[pos + 2].opcode == 0xA7 && code[pos + 3].opcode == 0x76 {
        crc_loc = c;
        pos += 4;
        return true;
    }
    return false;
}

// Match `cursor = cursor + 1`, either unchecked or Goose's checked signed i64 `i++`.
fn crc32_match_inc(
    code: const wdec::Instruction[:],
    pos: i64&,
    cursor: u32,
    is64: bool,
    t1_out: i32&,
    t2_out: i32&,
    t3_out: i32&,
) -> bool {
    let start = pos;
    let add_op: u16 = if is64 { 0x7C } else { 0x6A };
    t1_out = -1; t2_out = -1; t3_out = -1;
    // Unchecked `cursor + 1` or `1 + cursor`
    if pos + 3 < code.len {
        let c1, ok1 = crc32_const_u64(code[pos + 1], is64);
        if code[pos].opcode == 0x20 && code[pos].a == cursor && ok1 && c1 == 1
            && code[pos + 2].opcode == add_op && code[pos + 3].opcode == 0x21 && code[pos + 3].a == cursor {
            pos += 4;
            return true;
        }
        let c0, ok0 = crc32_const_u64(code[pos], is64);
        if ok0 && c0 == 1 && code[pos + 1].opcode == 0x20 && code[pos + 1].a == cursor
            && code[pos + 2].opcode == add_op && code[pos + 3].opcode == 0x21 && code[pos + 3].a == cursor {
            pos += 4;
            return true;
        }
    }
    // Goose checked signed i64 increment:
    //   local.get cursor; i64.const 1; local.set t1; local.tee t2; local.get t1; i64.add; local.set t3;
    //   local.get t2; local.get t3; i64.xor; local.get t1; local.get t3; i64.xor; i64.and;
    //   i64.const 0; i64.lt_s; if(void) { [i32.const ?; call ? | call ?]; unreachable } end;
    //   local.get t3; local.set cursor
    if is64 && pos + 20 < code.len
        && code[pos].opcode == 0x20 && code[pos].a == cursor
        && code[pos + 1].opcode == 0x42 && code[pos + 1].u64_val == 1
        && code[pos + 2].opcode == 0x21
        && code[pos + 3].opcode == 0x22
        && code[pos + 4].opcode == 0x20 && code[pos + 4].a == code[pos + 2].a
        && code[pos + 5].opcode == 0x7C
        && code[pos + 6].opcode == 0x21
        && code[pos + 7].opcode == 0x20 && code[pos + 7].a == code[pos + 3].a
        && code[pos + 8].opcode == 0x20 && code[pos + 8].a == code[pos + 6].a
        && code[pos + 9].opcode == 0x85
        && code[pos + 10].opcode == 0x20 && code[pos + 10].a == code[pos + 2].a
        && code[pos + 11].opcode == 0x20 && code[pos + 11].a == code[pos + 6].a
        && code[pos + 12].opcode == 0x85
        && code[pos + 13].opcode == 0x83
        && code[pos + 14].opcode == 0x42 && code[pos + 14].u64_val == 0
        && code[pos + 15].opcode == 0x53
        && code[pos + 16].opcode == 0x04 && (code[pos + 16].u64_val as! i64) == -64 {
        let t1 = code[pos + 2].a;
        let t2 = code[pos + 3].a;
        let t3 = code[pos + 6].a;
        if t1 == t2 || t1 == t3 || t2 == t3 || t1 == cursor || t2 == cursor || t3 == cursor {
            pos = start;
            return false;
        }
        var q = pos + 17;
        // Skip trap body `[i32.const imm] [call f] unreachable end`
        if q < code.len && code[q].opcode == 0x41 { q += 1; }
        if q < code.len && code[q].opcode == 0x10 { q += 1; }
        if q + 3 < code.len && code[q].opcode == 0x00 && code[q + 1].opcode == 0x0B
            && code[q + 2].opcode == 0x20 && code[q + 2].a == t3
            && code[q + 3].opcode == 0x21 && code[q + 3].a == cursor {
            t1_out = t1 as! i32;
            t2_out = t2 as! i32;
            t3_out = t3 as! i32;
            pos = q + 4;
            return true;
        }
    }
    pos = start;
    return false;
}

fn crc32_temp_clashes(tmp: i32, p: const Crc32Loop&) -> bool {
    if tmp < 0 { return false; }
    let u = tmp as u32;
    if u == p.cursor || u == p.limit || u == p.crc { return true; }
    if p.ptr_kind != 0 && u == p.ptr_loc { return true; }
    if p.tbl_kind == 1 && u == p.tbl_loc { return true; }
    return false;
}

fn crc32_match_loop(code: const wdec::Instruction[:], offsets: const i32[:], primary64: bool, plan: Crc32Loop&) -> bool {
    if code.len < 20 || code[0].opcode != 0x03 || (code[0].u64_val as! i64) != -64 { return false; }
    if code[1].opcode != 0x20 || code[2].opcode != 0x20 { return false; }
    let cursor = code[1].a;
    let limit = code[2].a;
    if cursor == limit || !vs_is_scalar_local(offsets, cursor) || !vs_is_scalar_local(offsets, limit) { return false; }
    let cop = code[3].opcode;
    if cop != 0x59 && cop != 0x5A && cop != 0x4E && cop != 0x4F { return false; }
    let is64 = cop == 0x59 || cop == 0x5A;
    if is64 != primary64 { return false; }
    let is_signed = cop == 0x59 || cop == 0x4E;
    if code[4].opcode != 0x0D || code[4].a != 1 { return false; }

    var pos: i64 = 5;
    var has_byte_tmp = false;
    var byte_tmp: u32 = 0;
    var ptr_kind: u8 = 0;
    var ptr_loc: u32 = 0;
    var ptr_imm: u64 = 0;
    var byte_off: u64 = 0;

    // Optional pre-load of byte into a temp local (e.g. Goose `for b in p`)
    var p_pre = pos;
    var pk0: u8 = 0;
    var pl0: u32 = 0;
    var pi0: u64 = 0;
    var bo0: u64 = 0;
    if crc32_match_byte_load(code, p_pre, offsets, cursor, is64, pk0, pl0, pi0, bo0)
        && p_pre < code.len && code[p_pre].opcode == 0x21
        && vs_is_scalar_local(offsets, code[p_pre].a)
        && code[p_pre].a != cursor && code[p_pre].a != limit {
        has_byte_tmp = true;
        byte_tmp = code[p_pre].a;
        ptr_kind = pk0;
        ptr_loc = pl0;
        ptr_imm = pi0;
        byte_off = bo0;
        pos = p_pre + 1;
    }

    var wrapped_block = false;
    if pos < code.len && code[pos].opcode == 0x02 && (code[pos].u64_val as! i64) == -64 {
        wrapped_block = true;
        pos += 1;
    }

    var crc_loc: u32 = 0;
    var tee_loc: i32 = -1;
    var tbl_kind: u8 = 0;
    var tbl_loc: u32 = 0;
    var tbl_imm: u64 = 0;
    var tbl_off: u64 = 0;
    var matched_upd = false;

    // Order A: tbl_load ^ (crc >> 8)
    var pa = pos;
    var ca1: u32 = 0;
    var ca2: u32 = 0;
    var ta: i32 = -1;
    var pka = ptr_kind; var pla = ptr_loc; var pia = ptr_imm; var boa = byte_off;
    var tka: u8 = 0; var tla: u32 = 0; var tia: u64 = 0; var toa: u64 = 0;
    if crc32_match_tbl_load(code, pa, offsets, cursor, is64, has_byte_tmp, byte_tmp, ca1, ta, pka, pla, pia, boa, tka, tla, tia, toa)
        && crc32_match_shr8(code, pa, ca2) && ca1 == ca2
        && pa + 1 < code.len && code[pa].opcode == 0x73 && code[pa + 1].opcode == 0x21 && code[pa + 1].a == ca1 {
        crc_loc = ca1; tee_loc = ta;
        ptr_kind = pka; ptr_loc = pla; ptr_imm = pia; byte_off = boa;
        tbl_kind = tka; tbl_loc = tla; tbl_imm = tia; tbl_off = toa;
        pos = pa + 2;
        matched_upd = true;
    }

    // Order B: (crc >> 8) ^ tbl_load
    if !matched_upd {
        var pb = pos;
        var cb1: u32 = 0;
        var cb2: u32 = 0;
        var tb: i32 = -1;
        var pkb = ptr_kind; var plb = ptr_loc; var pib = ptr_imm; var bob = byte_off;
        var tkb: u8 = 0; var tlb: u32 = 0; var tib: u64 = 0; var tob: u64 = 0;
        if crc32_match_shr8(code, pb, cb1)
            && crc32_match_tbl_load(code, pb, offsets, cursor, is64, has_byte_tmp, byte_tmp, cb2, tb, pkb, plb, pib, bob, tkb, tlb, tib, tob)
            && cb1 == cb2
            && pb + 1 < code.len && code[pb].opcode == 0x73 && code[pb + 1].opcode == 0x21 && code[pb + 1].a == cb1 {
            crc_loc = cb1; tee_loc = tb;
            ptr_kind = pkb; ptr_loc = plb; ptr_imm = pib; byte_off = bob;
            tbl_kind = tkb; tbl_loc = tlb; tbl_imm = tib; tbl_off = tob;
            pos = pb + 2;
            matched_upd = true;
        }
    }
    if !matched_upd { return false; }

    if wrapped_block {
        if pos >= code.len || code[pos].opcode != 0x0B { return false; }
        pos += 1;
    }

    var it1: i32 = -1;
    var it2: i32 = -1;
    var it3: i32 = -1;
    if !crc32_match_inc(code, pos, cursor, is64, it1, it2, it3) { return false; }
    if pos + 1 >= code.len || code[pos].opcode != 0x0C || code[pos].a != 0 || code[pos + 1].opcode != 0x0B {
        return false;
    }

    // Verify all aliasing invariants.
    if crc_loc == cursor || crc_loc == limit { return false; }
    if ptr_kind == 1 && (ptr_loc == cursor || ptr_loc == crc_loc) { return false; }
    if tbl_kind == 1 && (tbl_loc == cursor || tbl_loc == crc_loc) { return false; }

    plan = Crc32Loop {
        cursor: cursor,
        limit: limit,
        crc: crc_loc,
        is64: is64,
        is_signed: is_signed,
        ptr_kind: ptr_kind,
        ptr_loc: ptr_loc,
        ptr_imm: ptr_imm,
        byte_off: byte_off,
        tbl_kind: tbl_kind,
        tbl_loc: tbl_loc,
        tbl_imm: tbl_imm,
        tbl_off: tbl_off,
    };
    if has_byte_tmp && crc32_temp_clashes(byte_tmp as! i32, plan) { return false; }
    if has_byte_tmp && tee_loc == (byte_tmp as! i32) { return false; }
    if crc32_temp_clashes(tee_loc, plan) { return false; }
    if crc32_temp_clashes(it1, plan) || crc32_temp_clashes(it2, plan) || crc32_temp_clashes(it3, plan) {
        return false;
    }
    return true;
}

fn crc32_get_rodata(a: X64Asm&) -> i64 {
    if a.crc32_ro_off >= 0 { return a.crc32_ro_off; }
    while (a.rodata.len & 15) != 0 { a.rodata.push(0); }
    let base = a.rodata.len;
    // 1,024-byte reflected IEEE 802.3 CRC-32 table (poly 0xEDB88320)
    for n in 0..256 {
        var c = n as u32;
        for _ in 0..8 {
            c = if (c & 1) != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
        }
        binary::write_u32le(a.rodata, c);
    }
    // +1024: { rk1 = x^544 mod P (reflected << 1), rk2 = x^480 mod P (reflected << 1) }
    binary::write_u64le(a.rodata, 0x0000000154442bd4);
    binary::write_u64le(a.rodata, 0x00000001c6e41596);
    // +1040: { rk3 = x^160 mod P (reflected << 1), rk4 = x^96 mod P (reflected << 1) }
    binary::write_u64le(a.rodata, 0x00000001751997d0);
    binary::write_u64le(a.rodata, 0x00000000ccaa009e);
    // +1056: { mask32 = 0xFFFFFFFF, rk6 = x^64 mod P (reflected << 1) }
    binary::write_u64le(a.rodata, 0x00000000FFFFFFFF);
    binary::write_u64le(a.rodata, 0x0000000163cd6124);
    // +1072: { mu_rev = bitrev(floor(x^64 / P), 33), P_rev = bitrev(0x104c11db7, 33) }
    binary::write_u64le(a.rodata, 0x00000001f7011641);
    binary::write_u64le(a.rodata, 0x00000001db710641);
    a.crc32_ro_off = base;
    return base;
}

fn crc32_load_scalar(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], loc: u32, dst: u8, w64: bool) {
    let lr = vs.local_reg[loc];
    if lr >= 0 {
        let r = lr as! u8;
        if w64 || r != dst { x64_mov_rr(a, w64, dst, r); }
        else { x64_mov_rr(a, false, dst, r); }
    } else {
        x64_mov_rm(a, w64, dst, RBP, vs_ldisp(vs, offsets, loc));
    }
}

fn crc32_load_base(
    a: X64Asm&,
    vs: const X64VState&,
    offsets: const i32[:],
    kind: u8,
    loc: u32,
    imm: u64,
    dst: u8,
    is64: bool,
) {
    if kind == 0 {
        let v = if is64 { imm } else { imm & 0xFFFFFFFF };
        x64_mov_ri_opt(a, is64, dst, v);
    } else if kind == 1 {
        crc32_load_scalar(a, vs, offsets, loc, dst, is64);
    } else {
        let xr = vs.vlocal_reg[loc];
        if xr >= 0 {
            x64_movq_gpr_xmm(a, dst, xr as! u8);
        } else {
            x64_mov_rm(a, true, dst, RBP, vs_ldisp(vs, offsets, loc));
        }
    }
}

// Whether the loop at ip is one that x64_crc32_loop replaces. Rewriting it
// would hide it from the matcher.
fn x64_is_crc32_loop(m: const wdec::Module&, bi: i64, ip: i64) -> bool {
    if m.memories.len == 0 || m.insns[ip].opcode != 0x03 { return false; }
    let body = m.bodies[bi];
    let fn_ty = m.subtypes[m.functions[bi]];
    let code = m.insns[ip..body.insns_start + body.insns_len];
    if code.len < 20 || code[1].opcode != 0x20 || code[2].opcode != 0x20 || code[4].opcode != 0x0D { return false; }
    var offsets: i32[>..] = [];
    var at: i32 = 0;
    for l in 0..fn_ty.len1 + body.locals_len {
        offsets.push(at);
        let kind = if l < fn_ty.len1 { m.val_types[fn_ty.start1 + l].kind } else { m.local_types[body.locals_start + l - fn_ty.len1].kind };
        at += if kind == wtype::ValKind.V128 { 16 } else { 8 };
    }
    offsets.push(at);
    var plan = Crc32Loop {};
    return crc32_match_loop(code, offsets, m.memories[0].index_type == wtype::IndexType.I64, plan);
}

// Emit runtime-guarded PCLMULQDQ CRC-32 prefix before the scalar loop header.
// Returns true if a CRC-32 loop was matched and emitted.
fn x64_crc32_loop(
    a: X64Asm&,
    vs: X64VState&,
    offsets: const i32[:],
    code: const wdec::Instruction[:],
    primary64: bool,
) -> bool {
    var plan = Crc32Loop {};
    if !crc32_match_loop(code, offsets, primary64, plan) { return false; }

    vs_vpair_materialize(a, vs, offsets);
    vs_vcache_flush(a, vs, offsets, true);
    vs_gpcache_flush(a, vs, offsets, true);

    let ro = crc32_get_rodata(a);
    let l_scalar = x64_new_label(a);
    let l_bail = x64_new_label(a);
    let l_chk = x64_new_label(a);
    let l_fold4 = x64_new_label(a);
    let l_fold4_done = x64_new_label(a);

    // 1. Cheap pre-frame guard using only scratch RAX, RCX, RDX.
    // test byte [r15 + HW_CAPS_SLOT], 1
    a.code.append([0x41, 0xf6, 0x87]);
    binary::write_i32le(a.code, HW_CAPS_SLOT);
    a.code.push(1);
    x64_jcc(a, CC_E, l_scalar);

    crc32_load_scalar(a, vs, offsets, plan.cursor, RAX, plan.is64);
    crc32_load_scalar(a, vs, offsets, plan.limit, RCX, plan.is64);
    if plan.is_signed {
        x64_test_rr(a, plan.is64, RAX, RAX);
        x64_jcc(a, CC_L, l_scalar);
        x64_cmp_rr(a, plan.is64, RCX, RAX);
        x64_jcc(a, CC_LE, l_scalar);
    } else {
        x64_cmp_rr(a, plan.is64, RCX, RAX);
        x64_jcc(a, CC_BE, l_scalar);
    }
    // Both RAX and RCX are now non-negative (and zext32 when !is64).
    x64_sub_rr(a, true, RCX, RAX); // rcx = rem
    x64_cmp_ri(a, true, RCX, 129);
    x64_jcc(a, CC_B, l_scalar);

    // 2. Taken fast path: reserve 80 bytes and preserve RSI, RDI, R11, XMM4..6.
    x64_sub_ri(a, true, RSP, 80);
    x64_mov_mr(a, true, RSP, 0, RSI);
    x64_mov_mr(a, true, RSP, 8, RDI);
    x64_mov_mr(a, true, RSP, 16, R11);
    x64_movdqu_mr(a, RSP, 24, 4);
    x64_movdqu_mr(a, RSP, 40, 5);
    x64_movdqu_mr(a, RSP, 56, 6);

    // advance = (rem - 1) & ~63 (always >= 64, multiple of 64, leaves 1..64 tail bytes).
    x64_sub_ri(a, true, RCX, 1);
    x64_alu_ri(a, true, 4, RCX, -64); // and rcx, -64
    x64_mov_mr(a, true, RSP, 72, RCX);

    // Load all inputs BEFORE touching RSI, RDI, R11, XMM4..6 so pinned inputs stay intact.
    // RAX = cursor, RCX = advance.
    crc32_load_base(a, vs, offsets, plan.ptr_kind, plan.ptr_loc, plan.ptr_imm, RDX, plan.is64);
    if plan.is64 {
        x64_add_rr(a, true, RDX, RAX);
        x64_jcc(a, CC_B, l_bail);
        if plan.byte_off != 0 {
            x64_add_ri(a, true, RDX, plan.byte_off as! i32);
            x64_jcc(a, CC_B, l_bail);
        }
    } else {
        // 32-bit Wasm address wraps mod 2^32 before adding memarg offset; bail if base+cursor wraps 32-bit.
        x64_add_rr(a, true, RDX, RAX);
        x64_mov_rr(a, true, RAX, RDX);
        x64_add_rr(a, true, RAX, RCX);
        // Ensure every byte in [ptr+cursor, ptr+cursor+advance) stays within 32-bit address space
        // (so `base + i` never wraps mod 2^32 during the fast path).
        x64_shift_imm(a, true, 5, RAX, 32); // shr rax, 32
        x64_test_rr(a, true, RAX, RAX);
        x64_jcc(a, CC_NE, l_bail);
        if plan.byte_off != 0 {
            x64_add_ri(a, true, RDX, plan.byte_off as! i32);
        }
    }
    // Check end_off = RDX + RCX <= mem0_len (no wrap).
    x64_mov_rr(a, true, RAX, RDX);
    x64_add_rr(a, true, RAX, RCX);
    x64_jcc(a, CC_B, l_bail);
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, RAX, R15, a.mem0_len_slot); }
    else { x64_cmp_rr(a, true, RAX, R13); }
    x64_jcc(a, CC_A, l_bail);

    // Load initial 32-bit CRC into XMM0 (zero-extended in lanes 1..3).
    crc32_load_scalar(a, vs, offsets, plan.crc, RAX, false);
    x64_movd_xmm_gpr(a, 0, RAX);

    // Load table address into RAX.
    crc32_load_base(a, vs, offsets, plan.tbl_kind, plan.tbl_loc, plan.tbl_imm, RAX, plan.is64);
    // All Wasm local inputs have been consumed; RSI, RDI, R11, XMM4..6 are now free scratch!
    if plan.is64 {
        if plan.tbl_off != 0 {
            x64_add_ri(a, true, RAX, plan.tbl_off as! i32);
            x64_jcc(a, CC_B, l_bail);
        }
    } else {
        // Ensure tbl + 1020 never wraps mod 2^32 when computing 32-bit `tbl + (idx << 2)`.
        x64_mov_rr(a, true, R11, RAX);
        x64_add_ri(a, true, R11, 1024);
        x64_shift_imm(a, true, 5, R11, 32);
        x64_test_rr(a, true, R11, R11);
        x64_jcc(a, CC_NE, l_bail);
        if plan.tbl_off != 0 {
            x64_add_ri(a, true, RAX, plan.tbl_off as! i32);
        }
    }
    x64_mov_rr(a, true, R11, RAX);
    x64_add_ri(a, true, R11, 1024);
    x64_jcc(a, CC_B, l_bail);
    if a.free_r13_r14 || a.free_r13 { x64_alu_rm(a, true, 0x3B, R11, R15, a.mem0_len_slot); }
    else { x64_cmp_rr(a, true, R11, R13); }
    x64_jcc(a, CC_A, l_bail);

    // Convert linear-memory offsets to host pointers.
    x64_add_rr(a, true, RAX, R12); // RAX = &mem0[tbl]
    x64_add_rr(a, true, RDX, R12); // RDX = &mem0[src]
    x64_lea_rip(a, RSI, 2, ro);    // RSI = &rodata_ieee_tbl

    // 3. Exact 1,024-byte verification of linear-memory table vs IEEE 802.3 table (32B/iter).
    x64_sse_op(a, 0x66, 0xEF, 5, 5); // pxor xmm5, xmm5
    x64_xor_rr(a, false, RDI, RDI);
    x64_align16(a);
    x64_bind(a, l_chk);
    x64_movdqu_idx_d(a, 1, RAX, RDI, 0);
    x64_movdqu_idx_d(a, 2, RSI, RDI, 0);
    x64_sse_op(a, 0x66, 0xEF, 1, 2); // pxor xmm1, xmm2
    x64_sse_op(a, 0x66, 0xEB, 5, 1); // por xmm5, xmm1
    x64_movdqu_idx_d(a, 3, RAX, RDI, 16);
    x64_movdqu_idx_d(a, 4, RSI, RDI, 16);
    x64_sse_op(a, 0x66, 0xEF, 3, 4); // pxor xmm3, xmm4
    x64_sse_op(a, 0x66, 0xEB, 5, 3); // por xmm5, xmm3
    x64_add_ri(a, true, RDI, 32);
    x64_cmp_ri(a, true, RDI, 1024);
    x64_jcc(a, CC_B, l_chk);
    x64_sse38_op(a, 0x17, 5, 5); // ptest xmm5, xmm5
    x64_jcc(a, CC_NE, l_bail);

    // 4. 4-way PCLMULQDQ folding (64 bytes/iter; RDX = src, RCX = advance >= 64, XMM0 = init crc).
    x64_movdqu_rm(a, 1, RDX, 0);
    x64_sse_op(a, 0x66, 0xEF, 0, 1); // x0 = src[0..16] ^ init_crc
    x64_movdqu_rm(a, 1, RDX, 16);    // x1 = src[16..32]
    x64_movdqu_rm(a, 2, RDX, 32);    // x2 = src[32..48]
    x64_movdqu_rm(a, 3, RDX, 48);    // x3 = src[48..64]
    x64_add_ri(a, true, RDX, 64);
    x64_sub_ri(a, true, RCX, 64);
    x64_jcc(a, CC_E, l_fold4_done);

    x64_movdqu_rm(a, 4, RSI, 1024);  // xmm4 = { rk1, rk2 }
    x64_align16(a);
    x64_bind(a, l_fold4);
    // Stripe 0
    x64_sse_op(a, 0x66, 0x6F, 5, 0);        // movdqa xmm5, xmm0
    x64_sse3a_op_imm(a, 0x44, 0, 4, 0x00);  // pclmulqdq xmm0, xmm4, 0x00
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);  // pclmulqdq xmm5, xmm4, 0x11
    x64_movdqu_rm(a, 6, RDX, 0);
    x64_sse_op(a, 0x66, 0xEF, 0, 5);
    x64_sse_op(a, 0x66, 0xEF, 0, 6);
    // Stripe 1
    x64_sse_op(a, 0x66, 0x6F, 5, 1);
    x64_sse3a_op_imm(a, 0x44, 1, 4, 0x00);
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);
    x64_movdqu_rm(a, 6, RDX, 16);
    x64_sse_op(a, 0x66, 0xEF, 1, 5);
    x64_sse_op(a, 0x66, 0xEF, 1, 6);
    // Stripe 2
    x64_sse_op(a, 0x66, 0x6F, 5, 2);
    x64_sse3a_op_imm(a, 0x44, 2, 4, 0x00);
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);
    x64_movdqu_rm(a, 6, RDX, 32);
    x64_sse_op(a, 0x66, 0xEF, 2, 5);
    x64_sse_op(a, 0x66, 0xEF, 2, 6);
    // Stripe 3
    x64_sse_op(a, 0x66, 0x6F, 5, 3);
    x64_sse3a_op_imm(a, 0x44, 3, 4, 0x00);
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);
    x64_movdqu_rm(a, 6, RDX, 48);
    x64_sse_op(a, 0x66, 0xEF, 3, 5);
    x64_sse_op(a, 0x66, 0xEF, 3, 6);
    x64_add_ri(a, true, RDX, 64);
    x64_sub_ri(a, true, RCX, 64);
    x64_jcc(a, CC_NE, l_fold4);

    // 5. Fold 512 -> 128 bits using { rk3, rk4 }.
    x64_bind(a, l_fold4_done);
    x64_movdqu_rm(a, 4, RSI, 1040); // xmm4 = { rk3, rk4 }
    // Fold x0 -> x1
    x64_sse_op(a, 0x66, 0x6F, 5, 0);
    x64_sse3a_op_imm(a, 0x44, 0, 4, 0x00);
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);
    x64_sse_op(a, 0x66, 0xEF, 1, 0);
    x64_sse_op(a, 0x66, 0xEF, 1, 5);
    // Fold x1 -> x2
    x64_sse_op(a, 0x66, 0x6F, 5, 1);
    x64_sse3a_op_imm(a, 0x44, 1, 4, 0x00);
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);
    x64_sse_op(a, 0x66, 0xEF, 2, 1);
    x64_sse_op(a, 0x66, 0xEF, 2, 5);
    // Fold x2 -> x3
    x64_sse_op(a, 0x66, 0x6F, 5, 2);
    x64_sse3a_op_imm(a, 0x44, 2, 4, 0x00);
    x64_sse3a_op_imm(a, 0x44, 5, 4, 0x11);
    x64_sse_op(a, 0x66, 0xEF, 3, 2);
    x64_sse_op(a, 0x66, 0xEF, 3, 5);

    // 6. Fold 128 -> 64 bits.
    x64_movdqu_rm(a, 5, RSI, 1056); // xmm5 = { mask32, rk6 }
    x64_sse_op(a, 0x66, 0x6F, 0, 3);
    x64_sse3a_op_imm(a, 0x44, 0, 4, 0x10); // lo64(x3) * rk4
    x64_sse_shift_imm(a, 0x73, 3, 3, 8);   // psrldq xmm3, 8
    x64_sse_op(a, 0x66, 0xEF, 0, 3);       // xmm0 = 96-bit folded value
    x64_sse_op(a, 0x66, 0x6F, 1, 0);
    x64_sse_shift_imm(a, 0x73, 3, 1, 4);   // psrldq xmm1, 4
    x64_sse_op(a, 0x66, 0xDB, 0, 5);       // pand xmm0, { mask32, ... } -> lo32
    x64_sse3a_op_imm(a, 0x44, 0, 5, 0x10); // lo32 * rk6
    x64_sse_op(a, 0x66, 0xEF, 0, 1);       // xmm0 = 64-bit value

    // 7. Barrett reduction 64 -> 32 bits.
    x64_movdqu_rm(a, 4, RSI, 1072);        // xmm4 = { mu_rev, P_rev }
    x64_sse_op(a, 0x66, 0x6F, 1, 0);       // xmm1 = s
    x64_sse_op(a, 0x66, 0xDB, 0, 5);       // pand xmm0, mask32
    x64_sse3a_op_imm(a, 0x44, 0, 4, 0x00); // lo32(s) * mu_rev
    x64_sse_op(a, 0x66, 0xDB, 0, 5);       // q = lo32(...)
    x64_sse3a_op_imm(a, 0x44, 0, 4, 0x10); // q * P_rev
    x64_sse_op(a, 0x66, 0xEF, 0, 1);       // r = (q * P_rev) ^ s
    x64_pextrd(a, RAX, 0, 1);              // eax = final 32-bit CRC

    // 8. Restore all saved registers BEFORE writing back updated crc & cursor.
    x64_mov_rm(a, true, RCX, RSP, 72);
    x64_movdqu_rm(a, 4, RSP, 24);
    x64_movdqu_rm(a, 5, RSP, 40);
    x64_movdqu_rm(a, 6, RSP, 56);
    x64_mov_rm(a, true, RSI, RSP, 0);
    x64_mov_rm(a, true, RDI, RSP, 8);
    x64_mov_rm(a, true, R11, RSP, 16);
    x64_add_ri(a, true, RSP, 80);

    // Store updated crc (EAX) and advance cursor (+ RCX).
    let crc_r = vs.local_reg[plan.crc];
    if crc_r >= 0 {
        x64_mov_rr(a, false, crc_r as! u8, RAX);
    } else {
        x64_mov_mr(a, false, RBP, vs_ldisp(vs, offsets, plan.crc), RAX);
    }
    let cur_r = vs.local_reg[plan.cursor];
    if cur_r >= 0 {
        x64_add_rr(a, plan.is64, cur_r as! u8, RCX);
    } else {
        x64_mov_rm(a, plan.is64, RDX, RBP, vs_ldisp(vs, offsets, plan.cursor));
        x64_add_rr(a, plan.is64, RDX, RCX);
        x64_mov_mr(a, plan.is64, RBP, vs_ldisp(vs, offsets, plan.cursor), RDX);
    }
    x64_jmp(a, l_scalar);

    // Bailout path: restore all saved registers untouched and fall into scalar loop.
    x64_bind(a, l_bail);
    x64_movdqu_rm(a, 4, RSP, 24);
    x64_movdqu_rm(a, 5, RSP, 40);
    x64_movdqu_rm(a, 6, RSP, 56);
    x64_mov_rm(a, true, RSI, RSP, 0);
    x64_mov_rm(a, true, RDI, RSP, 8);
    x64_mov_rm(a, true, R11, RSP, 16);
    x64_add_ri(a, true, RSP, 80);

    x64_bind(a, l_scalar);
    vs_bound_kill(vs, plan.cursor);
    vs_bound_kill(vs, plan.crc);
    return true;
}
