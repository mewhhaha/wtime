namespace wval;

import std;
import binary;
import types.error;
import types.features;
import types.types;
import types.parallel;
import decode.module;
import decode.decoder;
import validate.validator;

// Compact 1-byte value tags for the streaming single-pass scalar validator
let SV_UNK: u8 = 0;
let SV_I32: u8 = 1;
let SV_I64: u8 = 2;
let SV_F32: u8 = 3;
let SV_F64: u8 = 4;
let SV_V128: u8 = 5;
let SV_FUNCREF: u8 = 6;
let SV_EXTERNREF: u8 = 7;

// Return codes from streaming body validator
let SV_OK: u8 = 0;
let SV_FALLBACK: u8 = 1;

struct FastCtrl {
    op: u8 = 0,          // 0=fn, 2=block, 3=loop, 4=if
    p_start: i32 = 0,
    p_len: i32 = 0,
    r_start: i32 = 0,
    r_len: i32 = 0,
    height: i32 = 0,
    unreach: bool = false,
}

root struct FastValCtx {
    // Per-function scratch reused across all bodies.
    vstack: u8[>..] = [],
    ctrls: FastCtrl[>..] = [],
    locals: u8[>..] = [],
    blk_types: u8[>..] = [],

    // Precomputed module-wide flat lookup tables
    mem_is64: bool[>..] = [],
    tbl_is64: bool[>..] = [],
    tbl_elem: u8[>..] = [],
    glob_tag: u8[>..] = [],
    glob_mut: bool[>..] = [],
    ty_p_start: i32[>..] = [],
    ty_p_len: i32[>..] = [],
    ty_r_start: i32[>..] = [],
    ty_r_len: i32[>..] = [],
    ty_ok: bool[>..] = [],
    fn_type_idx: u32[>..] = [],
    fn_fast_sig: u64[>..] = [],
    sig_tags: u8[>..] = [],
    needs_stack_restore: bool = false,
    has_deep_return: bool = false,
    saw_tail: bool = false,
    saw_indirect_tail: bool = false, // return_call_indirect; saw_tail is set too
    saw_v128_poly: bool = false,
    stack_peak: i64 = 0,
    maximum_nesting: i64 = 1,
}

fn sv_val_tag(vt: wtype::ValType) -> u8, bool {
    match vt.kind {
        I32 => { return SV_I32, true; },
        I64 => { return SV_I64, true; },
        F32 => { return SV_F32, true; },
        F64 => { return SV_F64, true; },
        V128 => { return SV_V128, true; },
        Ref => {
            if vt.ref_type.nullable {
                if vt.ref_type.heap.kind == wtype::HeapKind.Func { return SV_FUNCREF, true; }
                if vt.ref_type.heap.kind == wtype::HeapKind.Extern { return SV_EXTERNREF, true; }
            }
            return 0, false;
        },
    }
}

fn sv_init_tables(m: const wdec::Module&, ctx: FastValCtx&) {
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Memory {
            ctx.mem_is64.push(imp.mem_type.index_type == wtype::IndexType.I64);
        }
    }
    for mem in m.memories {
        ctx.mem_is64.push(mem.index_type == wtype::IndexType.I64);
    }
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Table {
            ctx.tbl_is64.push(imp.table_type.index_type == wtype::IndexType.I64);
            let t, ok = sv_val_tag(wtype::vt_ref(imp.table_type.element));
            ctx.tbl_elem.push(if ok { t } else { 255 });
        }
    }
    for tb in m.tables {
        ctx.tbl_is64.push(tb.ty.index_type == wtype::IndexType.I64);
        let t, ok = sv_val_tag(wtype::vt_ref(tb.ty.element));
        ctx.tbl_elem.push(if ok { t } else { 255 });
    }
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Global {
            let t, ok = sv_val_tag(imp.global_type.value);
            ctx.glob_tag.push(if ok { t } else { 255 });
            ctx.glob_mut.push(imp.global_type.mutable);
        }
    }
    for g in m.globals {
        let t, ok = sv_val_tag(g.ty.value);
        ctx.glob_tag.push(if ok { t } else { 255 });
        ctx.glob_mut.push(g.ty.mutable);
    }
    for st in m.subtypes {
        if st.comp_kind != wtype::CompositeKind.Func {
            ctx.ty_p_start.push(0);
            ctx.ty_p_len.push(0);
            ctx.ty_r_start.push(0);
            ctx.ty_r_len.push(0);
            ctx.ty_ok.push(false);
            continue;
        }
        var ok_all = true;
        let ps = ctx.sig_tags.len as! i32;
        for i in 0..st.len1 {
            let t, ok = sv_val_tag(m.val_types[st.start1 + i]);
            if !ok { ok_all = false; }
            ctx.sig_tags.push(t);
        }
        let rs = ctx.sig_tags.len as! i32;
        for i in 0..st.len2 {
            let t, ok = sv_val_tag(m.val_types[st.start2 + i]);
            if !ok { ok_all = false; }
            ctx.sig_tags.push(t);
        }
        ctx.ty_p_start.push(ps);
        ctx.ty_p_len.push(st.len1 as! i32);
        ctx.ty_r_start.push(rs);
        ctx.ty_r_len.push(st.len2 as! i32);
        ctx.ty_ok.push(ok_all);
    }
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.ExactFunc {
            ctx.fn_type_idx.push(imp.type_idx);
        }
    }
    for tidx in m.functions {
        ctx.fn_type_idx.push(tidx);
    }
    for tidx in ctx.fn_type_idx {
        let ct = tidx as i64;
        if ct < ctx.ty_ok.len && ctx.ty_ok[ct] && ctx.ty_p_len[ct] <= 6 && ctx.ty_r_len[ct] <= 2 {
            let ps = ctx.ty_p_start[ct] as i64;
            let pl = ctx.ty_p_len[ct] as i64;
            let rs = ctx.ty_r_start[ct] as i64;
            let rl = ctx.ty_r_len[ct] as i64;
            var packed: u64 = ((pl as u64) | ((rl as u64) << 4) | ((1 as u64) << 40));
            for k in 0..pl {
                packed |= (ctx.sig_tags[ps + k] as u64) << ((8 + k * 4) as u32);
            }
            for k in 0..rl {
                packed |= (ctx.sig_tags[rs + k] as u64) << ((32 + k * 4) as u32);
            }
            ctx.fn_fast_sig.push(packed);
        } else {
            ctx.fn_fast_sig.push(0);
        }
    }
    if ctx.ctrls.len < 256 { ctx.ctrls.resize(256, FastCtrl {}); }
}

fn sv_read_u32_slow(bytes: const u8[:], pos: i64&, end: i64, b0: u8) -> u32, bool {
    var result: u32 = b0 & 0x7F;
    var shift: u32 = 7;
    while pos < end {
        let b = bytes[pos];
        pos += 1;
        let low: u32 = b & 0x7F;
        if shift == 28 {
            if (b & 0x80) != 0 || low > 0x0F { return 0, false; }
        }
        result |= low << shift;
        if (b & 0x80) == 0 { return result, true; }
        shift += 7;
    }
    return 0, false;
}

fn sv_read_u64_slow(bytes: const u8[:], pos: i64&, end: i64, b0: u8) -> u64, bool {
    var result: u64 = b0 & 0x7F;
    var shift: u32 = 7;
    while pos < end {
        let b = bytes[pos];
        pos += 1;
        let low: u64 = b & 0x7F;
        if shift == 63 {
            if (b & 0x80) != 0 || low > 1 { return 0, false; }
        }
        result |= low << shift;
        if (b & 0x80) == 0 { return result, true; }
        shift += 7;
    }
    return 0, false;
}

fn sv_skip_signed_slow(bytes: const u8[:], pos: i64&, end: i64, bits: u32, b0: u8) -> i64, bool {
    var result: u64 = b0 & 0x7F;
    var shift: u32 = 7;
    var b: u8 = b0;
    while pos < end {
        b = bytes[pos];
        pos += 1;
        let low: u64 = b & 0x7F;
        if shift + 7 >= bits {
            if (b & 0x80) != 0 { return 0, false; }
            let rem_bits = bits - shift;
            let sign_bit: u8 = (1 as u8) << (rem_bits - 1);
            let mask: u8 = (0x7F as u8) & ~(((1 as u8) << rem_bits) - 1);
            if (b & sign_bit) != 0 {
                if (b & mask) != mask { return 0, false; }
            } else {
                if (b & mask) != 0 { return 0, false; }
            }
        }
        if shift < 64 {
            result |= low << shift;
        }
        shift += 7;
        if (b & 0x80) == 0 {
            if shift < 64 && (b & 0x40) != 0 {
                result |= (~0 as u64) << shift;
            }
            return result as! i64, true;
        }
    }
    return 0, false;
}

fn sv_grow_stack(vstack: u8[>..]&, need: i64, max_stack: i64) -> bool {
    if need > max_stack { return false; }
    var nc = if vstack.len == 0 { 512 } else { vstack.len * 2 };
    while nc < need { nc *= 2; }
    vstack.resize(if nc > max_stack { max_stack } else { nc }, 0);
    return true;
}

fn sv_pop1(vstack: u8[>..]&, vsp: i64&, h: i64, unreach: bool, expect: u8) -> bool {
    if vsp == h { return unreach; }
    vsp -= 1;
    let top = vstack[vsp];
    return top == expect || top == SV_UNK;
}

fn sv_pop_any(vstack: u8[>..]&, vsp: i64&, h: i64, unreach: bool) -> u8, bool {
    if vsp == h { return SV_UNK, unreach; }
    vsp -= 1;
    return vstack[vsp], true;
}

fn sv_pop2_push1(vstack: u8[>..]&, vsp: i64&, h: i64, unreach: bool, t1: u8, t2: u8, res: u8, max_stack: i64) -> bool {
    if vsp >= h + 2 {
        let b = vstack[vsp - 1];
        let a = vstack[vsp - 2];
        if (b != t2 && b != SV_UNK) || (a != t1 && a != SV_UNK) { return false; }
        vstack[vsp - 2] = res;
        vsp -= 1;
        return true;
    }
    if !sv_pop1(vstack, vsp, h, unreach, t2) { return false; }
    if !sv_pop1(vstack, vsp, h, unreach, t1) { return false; }
    if vsp >= vstack.len && !sv_grow_stack(vstack, vsp + 1, max_stack) { return false; }
    vstack[vsp] = res;
    vsp += 1;
    return true;
}

fn sv_pop1_push1(vstack: u8[>..]&, vsp: i64&, h: i64, unreach: bool, t1: u8, res: u8, max_stack: i64) -> bool {
    if vsp > h {
        let a = vstack[vsp - 1];
        if a != t1 && a != SV_UNK { return false; }
        vstack[vsp - 1] = res;
        return true;
    }
    if !unreach { return false; }
    if vsp >= vstack.len && !sv_grow_stack(vstack, vsp + 1, max_stack) { return false; }
    vstack[vsp] = res;
    vsp += 1;
    return true;
}

fn sv_pop_tags(vstack: u8[>..]&, vsp: i64&, h: i64, unreach: bool, tags: const u8[:], start: i64, len: i64) -> bool {
    var i = len - 1;
    while i >= 0 {
        if !sv_pop1(vstack, vsp, h, unreach, tags[start + i]) { return false; }
        i -= 1;
    }
    return true;
}

fn sv_push_tags(vstack: u8[>..]&, vsp: i64&, tags: const u8[:], start: i64, len: i64, max_stack: i64) -> bool {
    if vsp + len > max_stack { return false; }
    if vsp + len > vstack.len && !sv_grow_stack(vstack, vsp + len, max_stack) { return false; }
    for i in 0..len {
        vstack[vsp + i] = tags[start + i];
    }
    vsp += len;
    return true;
}

fn sv_read_memarg_check(
    bytes: const u8[:],
    pos: i64&,
    end: i64,
    ctx: FastValCtx&,
    features: const wtype::FeatureSet&,
    nat_align: u32,
) -> u8, u8 {
    if pos >= end { return 0, SV_FALLBACK; }
    let b0 = bytes[pos];
    pos += 1;
    var flags: u32 = b0;
    if b0 >= 0x80 {
        let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
        if !ok { return 0, SV_FALLBACK; }
        flags = v;
    }
    if flags >= 128 { return 0, SV_FALLBACK; }
    var mem_idx: u32 = 0;
    var align: u32 = flags;
    if (flags & 0x40) != 0 {
        if !features.multi_memory {
            return 0, SV_FALLBACK;
        }
        align = flags & 0x3F;
        if pos >= end { return 0, SV_FALLBACK; }
        let mb = bytes[pos];
        pos += 1;
        if mb < 0x80 { mem_idx = mb; }
        else {
            let v, ok = sv_read_u32_slow(bytes, pos, end, mb);
            if !ok { return 0, SV_FALLBACK; }
            mem_idx = v;
        }
    } else if flags >= 64 {
        return 0, SV_FALLBACK;
    }
    if pos >= end { return 0, SV_FALLBACK; }
    let ob = bytes[pos];
    pos += 1;
    var offset: u64 = ob;
    if ob >= 0x80 && !features.memory64 {
        let v, ok = sv_read_u32_slow(bytes, pos, end, ob);
        if !ok { return 0, SV_FALLBACK; }
        offset = v;
    } else if ob >= 0x80 {
        let v, ok = sv_read_u64_slow(bytes, pos, end, ob);
        if !ok { return 0, SV_FALLBACK; }
        offset = v;
    }
    if (mem_idx as i64) >= ctx.mem_is64.len {
        return 0, SV_FALLBACK;
    }
    if align > nat_align {
        return 0, SV_FALLBACK;
    }
    let is64 = ctx.mem_is64[mem_idx];
    if !is64 && offset > 0xFFFFFFFF {
        return 0, SV_FALLBACK;
    }
    return if is64 { SV_I64 } else { SV_I32 }, SV_OK;
}

// Leaf fast-path scanner for straight-line instructions and void control frames.
// Kept out of sv_validate_body so all hot loop state stays in pinned registers
// with zero call clobbers. Returns false to request immediate SV_FALLBACK.
fn sv_scan_fast(
    bytes: const u8[:],
    end: i64,
    locals: const u8[:],
    glob_tag: const u8[:],
    glob_mut: const bool[:],
    fn_fast_sig: const u64[:],
    vstack: u8[:],
    ctrls: FastCtrl[:],
    mem_tag: u8,
    allow_bulk: bool,
    allow_simd: bool,
    max_ctrl: i64,
    pos: i64&,
    vsp: i64&,
    cur_h: i64&,
    cur_unreach: bool&,
    csp: i64&,
    body_insns: i64&,
    needs_restore: bool&,
    max_nest: i64&,
    peak: i64&,
) -> bool {
    let n_locals = locals.len;
    let n_globals = glob_tag.len;
    let n_funcs = fn_fast_sig.len;
    let capacity = vstack.len;
    let ctrls_cap = if ctrls.len < max_ctrl { ctrls.len } else { max_ctrl };
    var pc = pos;
    var top = vsp;
    var h = cur_h;
    var unreach = cur_unreach;
    var c = csp;
    var insns = body_insns;
    var restore = needs_restore;
    var cpeak = max_nest;
    var vpeak = peak;
    var bad = false;

    while pc + 4 < end && top + 2 < capacity {
        let code = bytes[pc];
        if unreach {
            if code == 0x0B {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                c -= 1;
                let parent = ctrls[c - 1];
                h = parent.height;
                unreach = parent.unreach;
                pc += 1;
                insns += 1;
                continue;
            }
            if code == 0x05 {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.op != 0x04 || cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                ctrls[c - 1].op = 0x05;
                ctrls[c - 1].unreach = false;
                unreach = false;
                pc += 1;
                insns += 1;
                continue;
            }
            if code == 0x00 {
                top = h;
                pc += 1;
                insns += 1;
                continue;
            }
            break;
        }
        match code {
            0x20 => {
                let imm = bytes[pc + 1];
                if imm < 128 {
                    if (imm as i64) >= n_locals { bad = true; break; }
                    vstack[top] = locals[imm];
                    top += 1;
                    pc += 2;
                } else {
                    let b1 = bytes[pc + 2];
                    if b1 >= 128 { break; }
                    let idx = ((imm & 0x7F) as i64) | ((b1 as i64) << 7);
                    if idx >= n_locals { bad = true; break; }
                    vstack[top] = locals[idx];
                    top += 1;
                    pc += 3;
                }
            },
            0x41, 0x42 => {
                let imm = bytes[pc + 1];
                var adv: i64 = 2;
                if imm >= 128 {
                    if bytes[pc + 2] < 128 { adv = 3; }
                    else if bytes[pc + 3] < 128 { adv = 4; }
                    else if code == 0x42 && bytes[pc + 4] < 128 { adv = 5; }
                    else { break; }
                }
                vstack[top] = if code == 0x41 { SV_I32 } else { SV_I64 };
                top += 1;
                pc += adv;
            },
            0x10 => {
                let imm = bytes[pc + 1];
                var fidx: i64 = imm as i64;
                var adv: i64 = 2;
                if imm >= 128 {
                    let b1 = bytes[pc + 2];
                    if b1 >= 128 { break; }
                    fidx = ((imm & 0x7F) as i64) | ((b1 as i64) << 7);
                    adv = 3;
                }
                if fidx >= n_funcs { break; }
                let sig = fn_fast_sig[fidx];
                if sig == 0 { break; }
                let np = (sig & 0xF) as i64;
                if top - h < np { break; }
                let pbase = top - np;
                var ok_p = true;
                var pshift: u32 = 8;
                for k in 0..np {
                    if vstack[pbase + k] != ((sig >> pshift) & 0xF) as! u8 { ok_p = false; break; }
                    pshift += 4;
                }
                if !ok_p { break; }
                top = pbase;
                let nr = ((sig >> 4) & 0xF) as i64;
                if nr >= 1 { vstack[top] = ((sig >> 32) & 0xF) as! u8; top += 1; }
                if nr == 2 { vstack[top] = ((sig >> 36) & 0xF) as! u8; top += 1; }
                pc += adv;
            },
            0x21, 0x22 => {
                if top <= h { break; }
                let imm = bytes[pc + 1];
                var idx: i64 = imm as i64;
                var adv: i64 = 2;
                if imm >= 128 {
                    let b1 = bytes[pc + 2];
                    if b1 >= 128 { break; }
                    idx = ((imm & 0x7F) as i64) | ((b1 as i64) << 7);
                    adv = 3;
                }
                if idx >= n_locals || vstack[top - 1] != locals[idx] { break; }
                if code == 0x21 { top -= 1; }
                pc += adv;
            },
            0x0B => {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                c -= 1;
                let parent = ctrls[c - 1];
                h = parent.height;
                unreach = parent.unreach;
                pc += 1;
            },
            0x02, 0x03, 0x04 => {
                let imm = bytes[pc + 1];
                if imm != 0x40 || c >= ctrls_cap { break; }
                if code == 0x04 {
                    if top <= h || vstack[top - 1] != SV_I32 { break; }
                    top -= 1;
                }
                ctrls[c] = FastCtrl {
                    op: code,
                    p_start: -1, p_len: 0,
                    r_start: -1, r_len: 0,
                    height: top as! i32,
                    unreach: false,
                };
                c += 1;
                if c > cpeak { cpeak = c; }
                h = top;
                pc += 2;
            },
            0x05 => {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.op != 0x04 || cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                ctrls[c - 1].op = 0x05;
                ctrls[c - 1].unreach = false;
                pc += 1;
            },
            0x0C => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= c { break; }
                let target = ctrls[c - 1 - (imm as i64)];
                if (if target.op == 0x03 { target.p_len } else { target.r_len }) != 0 { break; }
                if top > (target.height as i64) { restore = true; }
                top = h;
                unreach = true;
                ctrls[c - 1].unreach = true;
                pc += 2;
            },
            0x0D => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= c || top <= h || vstack[top - 1] != SV_I32 { break; }
                let target = ctrls[c - 1 - (imm as i64)];
                if (if target.op == 0x03 { target.p_len } else { target.r_len }) != 0 { break; }
                top -= 1;
                if top > (target.height as i64) { restore = true; }
                pc += 2;
            },
            0x00 => {
                top = h;
                unreach = true;
                ctrls[c - 1].unreach = true;
                pc += 1;
            },
            0x01 => { pc += 1; },
            0x1A => {
                if top <= h || vstack[top - 1] == SV_V128 { break; }
                top -= 1;
                pc += 1;
            },
            0x1B => {
                if top < h + 3 || vstack[top - 1] != SV_I32 { break; }
                let t2 = vstack[top - 2];
                let t1 = vstack[top - 3];
                if t1 != t2 || t1 == SV_V128 || t1 == SV_FUNCREF || t1 == SV_EXTERNREF || t1 == SV_UNK { break; }
                top -= 2;
                pc += 1;
            },
            0x23 => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= n_globals { break; }
                let gt = glob_tag[imm];
                if gt == 255 { break; }
                vstack[top] = gt;
                top += 1;
                pc += 2;
            },
            0x24 => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= n_globals || !glob_mut[imm] || top <= h { break; }
                let gt = glob_tag[imm];
                if gt == 255 || vstack[top - 1] != gt { break; }
                top -= 1;
                pc += 2;
            },
            0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78 => {
                if top < h + 2 || vstack[top - 1] != SV_I32 || vstack[top - 2] != SV_I32 { break; }
                top -= 1;
                pc += 1;
            },
            0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A => {
                if top < h + 2 || vstack[top - 1] != SV_I64 || vstack[top - 2] != SV_I64 { break; }
                top -= 1;
                pc += 1;
            },
            0x45 => {
                if top <= h || vstack[top - 1] != SV_I32 { break; }
                pc += 1;
            },
            0x50 => {
                if top <= h || vstack[top - 1] != SV_I64 { break; }
                vstack[top - 1] = SV_I32;
                pc += 1;
            },
            0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F => {
                if top < h + 2 || vstack[top - 1] != SV_I32 || vstack[top - 2] != SV_I32 { break; }
                top -= 1;
                pc += 1;
            },
            0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A => {
                if top < h + 2 || vstack[top - 1] != SV_I64 || vstack[top - 2] != SV_I64 { break; }
                vstack[top - 2] = SV_I32;
                top -= 1;
                pc += 1;
            },
            0xA7 => {
                if top <= h || vstack[top - 1] != SV_I64 { break; }
                vstack[top - 1] = SV_I32;
                pc += 1;
            },
            0xAC, 0xAD => {
                if top <= h || vstack[top - 1] != SV_I32 { break; }
                vstack[top - 1] = SV_I64;
                pc += 1;
            },
            0x28, 0x29 => {
                let imm = bytes[pc + 1];
                if imm > code - 0x26 || top <= h || vstack[top - 1] != mem_tag { break; }
                var adv: i64 = 3;
                if bytes[pc + 2] >= 128 {
                    if bytes[pc + 3] < 128 { adv = 4; }
                    else { break; }
                }
                vstack[top - 1] = if code == 0x29 { SV_I64 } else { SV_I32 };
                pc += adv;
            },
            0x2D => {
                let imm = bytes[pc + 1];
                if imm != 0 || top <= h || vstack[top - 1] != mem_tag { break; }
                var adv: i64 = 3;
                if bytes[pc + 2] >= 128 {
                    if bytes[pc + 3] < 128 { adv = 4; }
                    else { break; }
                }
                vstack[top - 1] = SV_I32;
                pc += adv;
            },
            0x36, 0x37, 0x3A => {
                let imm = bytes[pc + 1];
                let t: u8 = if code == 0x37 { SV_I64 } else { SV_I32 };
                let align: u8 = if code == 0x3A { 0 } else { code - 0x34 };
                if imm > align || top < h + 2 || vstack[top - 1] != t || vstack[top - 2] != mem_tag { break; }
                var adv: i64 = 3;
                if bytes[pc + 2] >= 128 {
                    if bytes[pc + 3] < 128 { adv = 4; }
                    else { break; }
                }
                top -= 2;
                pc += adv;
            },
            0xFC => {
                if !allow_bulk || mem_tag == 255 { break; }
                let imm = bytes[pc + 1];
                if imm == 10 && bytes[pc + 2] == 0 && bytes[pc + 3] == 0 {
                    if top < h + 3 || vstack[top - 1] != mem_tag || vstack[top - 2] != mem_tag || vstack[top - 3] != mem_tag { break; }
                    top -= 3;
                    pc += 4;
                } else if imm == 11 && bytes[pc + 2] == 0 {
                    if top < h + 3 || vstack[top - 1] != mem_tag || vstack[top - 2] != SV_I32 || vstack[top - 3] != mem_tag { break; }
                    top -= 3;
                    pc += 3;
                } else { break; }
            },
            0xFD => {
                if !allow_simd { break; }
                let imm = bytes[pc + 1];
                if imm == 29 {
                    if top <= h || vstack[top - 1] != SV_V128 || bytes[pc + 2] >= 2 { break; }
                    vstack[top - 1] = SV_I64;
                    pc += 3;
                } else if imm == 0 {
                    if bytes[pc + 2] > 4 || bytes[pc + 3] >= 128 || top <= h || vstack[top - 1] != mem_tag { break; }
                    vstack[top - 1] = SV_V128;
                    pc += 4;
                } else if imm == 11 {
                    if bytes[pc + 2] > 4 || bytes[pc + 3] >= 128 || top < h + 2 || vstack[top - 1] != SV_V128 || vstack[top - 2] != mem_tag { break; }
                    top -= 2;
                    pc += 4;
                } else if imm == 12 {
                    if pc + 18 > end { break; }
                    vstack[top] = SV_V128;
                    top += 1;
                    pc += 18;
                } else if imm == 18 {
                    if top <= h || vstack[top - 1] != SV_I64 { break; }
                    vstack[top - 1] = SV_V128;
                    pc += 2;
                } else if imm == 30 {
                    if bytes[pc + 2] >= 2 || top < h + 2 || vstack[top - 1] != SV_I64 || vstack[top - 2] != SV_V128 { break; }
                    top -= 1;
                    pc += 3;
                } else { break; }
            },
            _ => { break; },
        }
        if top > vpeak { vpeak = top; }
        insns += 1;
    }
    pos = pc;
    vsp = top;
    cur_h = h;
    cur_unreach = unreach;
    csp = c;
    body_insns = insns;
    needs_restore = restore;
    max_nest = cpeak;
    peak = vpeak;
    return !bad;
}

fn sv_validate_body(
    bytes: const u8[:],
    m: wdec::Module&,
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    bi: i64,
    ctx: FastValCtx&,
    total_locals: i64&,
    total_insns: i64&,
) -> u8 {
    let tidx = m.functions[bi];
    if !ctx.ty_ok[tidx] { return SV_FALLBACK; }

    let sp = m.bodies[bi].body_span;
    var pos: i64 = sp.start;
    let end: i64 = sp.end;

    ctx.locals.clear();
    ctx.blk_types.clear();
    ctx.needs_stack_restore = false;
    ctx.has_deep_return = false;
    ctx.saw_tail = false;
    ctx.saw_indirect_tail = false;
    ctx.saw_v128_poly = false;
    ctx.stack_peak = 0;
    ctx.maximum_nesting = 1;

    let p_start: i64 = ctx.ty_p_start[tidx];
    let p_len: i64 = ctx.ty_p_len[tidx];
    let r_start: i64 = ctx.ty_r_start[tidx];
    let r_len: i64 = ctx.ty_r_len[tidx];
    for i in 0..p_len {
        ctx.locals.push(ctx.sig_tags[p_start + i]);
    }

    if pos >= end { return SV_FALLBACK; }
    let lb0 = bytes[pos]; pos += 1;
    var n_decls: u32 = lb0;
    if lb0 >= 0x80 {
        let v, ok = sv_read_u32_slow(bytes, pos, end, lb0);
        if !ok { return SV_FALLBACK; }
        n_decls = v;
    }
    var fn_locals: i64 = 0;
    for _ in 0..n_decls {
        if pos >= end { return SV_FALLBACK; }
        let cb0 = bytes[pos]; pos += 1;
        var cnt_u32: u32 = cb0;
        if cb0 >= 0x80 {
            let v, ok = sv_read_u32_slow(bytes, pos, end, cb0);
            if !ok { return SV_FALLBACK; }
            cnt_u32 = v;
        }
        if pos >= end { return SV_FALLBACK; }
        let tb = bytes[pos];
        var tag: u8 = 0;
        if tb == 0x7F { tag = SV_I32; pos += 1; }
        else if tb == 0x7E { tag = SV_I64; pos += 1; }
        else if tb == 0x7D { tag = SV_F32; pos += 1; }
        else if tb == 0x7C { tag = SV_F64; pos += 1; }
        else if tb == 0x7B {
            if !features.simd128 { return SV_FALLBACK; }
            tag = SV_V128; pos += 1;
        } else if tb == 0x70 {
            if !features.reference_types { return SV_FALLBACK; }
            tag = SV_FUNCREF; pos += 1;
        } else if tb == 0x6F {
            if !features.reference_types { return SV_FALLBACK; }
            tag = SV_EXTERNREF; pos += 1;
        } else {
            return SV_FALLBACK;
        }
        let cnt: i64 = cnt_u32;
        fn_locals += cnt;
        if fn_locals > limits.max_locals || total_locals + fn_locals > limits.max_total_locals {
            return SV_FALLBACK;
        }
        for _ in 0..cnt {
            ctx.locals.push(tag);
        }
    }

    let frs = ctx.blk_types.len as! i32;
    for i in 0..r_len { ctx.blk_types.push(ctx.sig_tags[r_start + i]); }
    if ctx.ctrls.len == 0 { ctx.ctrls.resize(256, FastCtrl {}); }
    ctx.ctrls[0] = FastCtrl {
        op: 0,
        p_start: frs, p_len: 0,
        r_start: frs, r_len: r_len as! i32,
        height: 0,
        unreach: false,
    };
    var csp: i64 = 1;

    let max_stack = limits.max_stack_height;
    let max_ctrl = limits.max_stack_height;
    let max_insns = limits.max_instructions;
    let n_locals = ctx.locals.len;
    let n_globals = ctx.glob_tag.len;
    let n_funcs = ctx.fn_type_idx.len;
    let n_tables = ctx.tbl_is64.len;
    let n_mems = ctx.mem_is64.len;
    let n_types = ctx.ty_ok.len;
    let n_data = m.data.len;
    let allow_simd = features.simd128;
    let allow_bulk = features.bulk_memory;
    let allow_signext = features.sign_extension;
    let allow_sat = features.saturating_float_to_int;
    let allow_reftypes = features.reference_types;
    let allow_tail = features.tail_call;
    let allow_multival = features.multi_value;
    let allow_wide = features.wide_arithmetic;

    var vsp: i64 = 0;
    var cur_h: i64 = 0;
    var cur_unreach = false;
    var body_insns: i64 = 0;

    // Keep the cursor, stack height, and local slice views in registers across
    // straight-line scalar instructions. Stop before a slow immediate or stack growth,
    // leaving that opcode for the full dispatch below.
    let mem_tag: u8 = if n_mems == 0 { 255 } else if ctx.mem_is64[0] { SV_I64 } else { SV_I32 };
    let locals: const u8[:] = ctx.locals;
    let glob_tag: const u8[:] = ctx.glob_tag;
    let glob_mut: const bool[:] = ctx.glob_mut;
    let fn_fast_sig: const u64[:] = ctx.fn_fast_sig;
    while pos < end {
        if !sv_scan_fast(
            bytes, end, locals, glob_tag, glob_mut, fn_fast_sig, ctx.vstack, ctx.ctrls,
            mem_tag, allow_bulk, allow_simd, max_ctrl,
            pos, vsp, cur_h, cur_unreach, csp, body_insns, ctx.needs_stack_restore,
            ctx.maximum_nesting, ctx.stack_peak,
        ) { return SV_FALLBACK; }
        if pos >= end { return SV_FALLBACK; }
        let op = bytes[pos];
        pos += 1;
        body_insns += 1;
        if total_insns + body_insns > max_insns {
            return SV_FALLBACK;
        }

        // Locals and integer literals dominate compiler-generated bodies.
        // Handle their common one-byte immediates before general dispatch.
        if op >= 0x20 && op <= 0x22 {
            if pos >= end { return SV_FALLBACK; }
            let b0 = bytes[pos]; pos += 1;
            var idx: u32 = b0;
            if b0 >= 0x80 {
                let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                if !ok { return SV_FALLBACK; }
                idx = v;
            }
            if (idx as i64) >= n_locals { return SV_FALLBACK; }
            let tag = locals[idx];
            if op != 0x20 {
                if vsp > cur_h {
                    vsp -= 1;
                    let top = ctx.vstack[vsp];
                    if top != tag && top != SV_UNK {
                        return SV_FALLBACK;
                    }
                } else if !cur_unreach {
                    return SV_FALLBACK;
                }
            }
            if op != 0x21 {
                if vsp >= ctx.vstack.len {
                    if !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) { return SV_FALLBACK; }
                }
                ctx.vstack[vsp] = tag;
                vsp += 1;
                if vsp > ctx.stack_peak { ctx.stack_peak = vsp; }
            }
            continue;
        }
        if op == 0x41 || op == 0x42 {
            if pos >= end { return SV_FALLBACK; }
            let b0 = bytes[pos]; pos += 1;
            if b0 >= 0x80 {
                if pos < end && bytes[pos] < 0x80 { pos += 1; }
                else {
                    let _, ok = sv_skip_signed_slow(bytes, pos, end, if op == 0x41 { 32 } else { 64 }, b0);
                    if !ok { return SV_FALLBACK; }
                }
            }
            if vsp >= ctx.vstack.len {
                if !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) { return SV_FALLBACK; }
            }
            ctx.vstack[vsp] = if op == 0x41 { SV_I32 } else { SV_I64 };
            vsp += 1;
            if vsp > ctx.stack_peak { ctx.stack_peak = vsp; }
            continue;
        }

        match op {
            0x00 => {
                vsp = cur_h;
                cur_unreach = true;
                ctx.ctrls[csp - 1].unreach = true;
            },
            0x01 => { /* nop */ },
            0x02, 0x03, 0x04 => {
                if op == 0x04 {
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                        return SV_FALLBACK;
                    }
                }
                if csp >= max_ctrl {
                    return SV_FALLBACK;
                }
                if csp >= ctx.ctrls.len {
                    let nc = ctx.ctrls.len * 2;
                    ctx.ctrls.resize(if nc > max_ctrl { max_ctrl } else { nc }, FastCtrl {});
                }
                if pos >= end { return SV_FALLBACK; }
                let bt0 = bytes[pos];
                var bps = ctx.blk_types.len as! i32;
                var bpl: i32 = 0;
                var brs = bps;
                var brl: i32 = 0;
                if bt0 == 0x40 {
                    pos += 1;
                } else if bt0 == 0x7F {
                    pos += 1; ctx.blk_types.push(SV_I32); brl = 1;
                } else if bt0 == 0x7E {
                    pos += 1; ctx.blk_types.push(SV_I64); brl = 1;
                } else if bt0 == 0x7D {
                    pos += 1; ctx.blk_types.push(SV_F32); brl = 1;
                } else if bt0 == 0x7C {
                    pos += 1; ctx.blk_types.push(SV_F64); brl = 1;
                } else if bt0 == 0x7B {
                    if !allow_simd { return SV_FALLBACK; }
                    pos += 1; ctx.blk_types.push(SV_V128); brl = 1;
                } else if bt0 == 0x70 {
                    if !allow_reftypes { return SV_FALLBACK; }
                    pos += 1; ctx.blk_types.push(SV_FUNCREF); brl = 1;
                } else if bt0 == 0x6F {
                    if !allow_reftypes { return SV_FALLBACK; }
                    pos += 1; ctx.blk_types.push(SV_EXTERNREF); brl = 1;
                } else if bt0 == 0x63 || bt0 == 0x64 {
                    return SV_FALLBACK;
                } else {
                    pos += 1;
                    var bt_i64: i64 = 0;
                    if bt0 < 0x80 {
                        bt_i64 = if bt0 < 0x40 { bt0 as i64 } else { (bt0 as i64) - 128 };
                    } else {
                        let v, ok = sv_skip_signed_slow(bytes, pos, end, 33, bt0);
                        if !ok { return SV_FALLBACK; }
                        bt_i64 = v;
                    }
                    if bt_i64 < 0 { return SV_FALLBACK; }
                    if !allow_multival {
                        return SV_FALLBACK;
                    }
                    if bt_i64 >= n_types {
                        return SV_FALLBACK;
                    }
                    if !ctx.ty_ok[bt_i64] { return SV_FALLBACK; }
                    let tps: i64 = ctx.ty_p_start[bt_i64];
                    let tpl: i64 = ctx.ty_p_len[bt_i64];
                    let trs: i64 = ctx.ty_r_start[bt_i64];
                    let trl: i64 = ctx.ty_r_len[bt_i64];
                    for k in 0..tpl { ctx.blk_types.push(ctx.sig_tags[tps + k]); }
                    brs = ctx.blk_types.len as! i32;
                    for k in 0..trl { ctx.blk_types.push(ctx.sig_tags[trs + k]); }
                    bpl = tpl as! i32;
                    brl = trl as! i32;
                }
                if bpl > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, bps, bpl) {
                        return SV_FALLBACK;
                    }
                }
                let nh = vsp;
                ctx.ctrls[csp] = FastCtrl {
                    op: op,
                    p_start: bps, p_len: bpl,
                    r_start: brs, r_len: brl,
                    height: nh as! i32,
                    unreach: false,
                };
                csp += 1;
                if csp > ctx.maximum_nesting { ctx.maximum_nesting = csp; }
                cur_h = nh;
                cur_unreach = false;
                if bpl > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, bps, bpl, max_stack) {
                        return SV_FALLBACK;
                    }
                }
            },
            0x05 => {
                let ci = csp - 1;
                let cf = ctx.ctrls[ci];
                if cf.op != 0x04 {
                    return SV_FALLBACK;
                }
                if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, cf.r_start, cf.r_len) {
                    return SV_FALLBACK;
                }
                if vsp != cur_h {
                    return SV_FALLBACK;
                }
                ctx.ctrls[ci].op = 0x05;
                ctx.ctrls[ci].unreach = false;
                cur_unreach = false;
                if cf.p_len > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, cf.p_start, cf.p_len, max_stack) {
                        return SV_FALLBACK;
                    }
                }
            },
            0x0B => {
                csp -= 1;
                let cf = ctx.ctrls[csp];
                if cf.op == 0x04 {
                    if cf.p_len != cf.r_len {
                        return SV_FALLBACK;
                    }
                    for k in 0..cf.p_len {
                        if ctx.blk_types[cf.p_start + k] != ctx.blk_types[cf.r_start + k] {
                            return SV_FALLBACK;
                        }
                    }
                }
                if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, cf.r_start, cf.r_len) {
                    return SV_FALLBACK;
                }
                if vsp != cur_h {
                    return SV_FALLBACK;
                }
                if csp == 0 {
                    if pos != end {
                        return SV_FALLBACK;
                    }
                    total_locals += fn_locals;
                    total_insns += body_insns;
                    return SV_OK;
                }
                let parent = ctx.ctrls[csp - 1];
                cur_h = parent.height;
                cur_unreach = parent.unreach;
                if cf.r_len > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, cf.r_start, cf.r_len, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                if cf.p_start >= 0 { ctx.blk_types.resize(cf.p_start, 0); }
            },
            0x0C, 0x0D => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var depth: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    depth = v;
                }
                if (depth as i64) >= csp {
                    return SV_FALLBACK;
                }
                if op == 0x0D {
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                        return SV_FALLBACK;
                    }
                }
                let target = ctx.ctrls[csp - 1 - (depth as i64)];
                let ls: i64 = if target.op == 0x03 { target.p_start } else { target.r_start };
                let ll: i64 = if target.op == 0x03 { target.p_len } else { target.r_len };
                if ll > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, ls, ll) {
                        return SV_FALLBACK;
                    }
                }
                if vsp > (target.height as i64) { ctx.needs_stack_restore = true; }
                if op == 0x0C {
                    vsp = cur_h;
                    cur_unreach = true;
                    ctx.ctrls[csp - 1].unreach = true;
                } else if ll > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, ls, ll, max_stack) {
                        return SV_FALLBACK;
                    }
                }
            },
            0x0E => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var n_lbls: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    n_lbls = v;
                }
                if (n_lbls as i64) > limits.max_instructions {
                    return SV_FALLBACK;
                }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                    return SV_FALLBACK;
                }
                let start_pos = pos;
                var k: u32 = 0;
                while k < n_lbls {
                    if pos >= end { return SV_FALLBACK; }
                    let lb = bytes[pos]; pos += 1;
                    if lb >= 0x80 {
                        let _, ok = sv_read_u32_slow(bytes, pos, end, lb);
                        if !ok { return SV_FALLBACK; }
                    }
                    k += 1;
                }
                if pos >= end { return SV_FALLBACK; }
                let db = bytes[pos]; pos += 1;
                var def_d: u32 = db;
                if db >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, db);
                    if !ok { return SV_FALLBACK; }
                    def_d = v;
                }
                let end_pos = pos;
                if (def_d as i64) >= csp {
                    return SV_FALLBACK;
                }
                let def_t = ctx.ctrls[csp - 1 - (def_d as i64)];
                let dls: i64 = if def_t.op == 0x03 { def_t.p_start } else { def_t.r_start };
                let dll: i64 = if def_t.op == 0x03 { def_t.p_len } else { def_t.r_len };

                pos = start_pos;
                k = 0;
                while k < n_lbls {
                    let lb = bytes[pos]; pos += 1;
                    var ld: u32 = lb;
                    if lb >= 0x80 { let v, _ = sv_read_u32_slow(bytes, pos, end, lb); ld = v; }
                    if (ld as i64) >= csp {
                        return SV_FALLBACK;
                    }
                    let lt = ctx.ctrls[csp - 1 - (ld as i64)];
                    let tls: i64 = if lt.op == 0x03 { lt.p_start } else { lt.r_start };
                    let tll: i64 = if lt.op == 0x03 { lt.p_len } else { lt.r_len };
                    if tll != dll { return SV_FALLBACK; }
                    if vsp > (lt.height as i64) + tll { ctx.needs_stack_restore = true; }
                    for ti in 0..dll {
                        if ctx.blk_types[tls + ti] != ctx.blk_types[dls + ti] {
                            return SV_FALLBACK;
                        }
                    }
                    k += 1;
                }
                pos = end_pos;
                if vsp > (def_t.height as i64) + dll { ctx.needs_stack_restore = true; }
                if dll > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, dls, dll) {
                        return SV_FALLBACK;
                    }
                }
                vsp = cur_h;
                cur_unreach = true;
                ctx.ctrls[csp - 1].unreach = true;
            },
            0x0F => {
                let fn_cf = ctx.ctrls[0];
                if fn_cf.r_len > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, fn_cf.r_start, fn_cf.r_len) {
                        return SV_FALLBACK;
                    }
                }
                if vsp > 0 { ctx.has_deep_return = true; }
                vsp = cur_h;
                cur_unreach = true;
                ctx.ctrls[csp - 1].unreach = true;
            },
            0x10, 0x12 => {
                if op == 0x12 {
                    if !allow_tail { return SV_FALLBACK; }
                    ctx.saw_tail = true;
                }
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var fidx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    fidx = v;
                }
                if (fidx as i64) >= n_funcs {
                    return SV_FALLBACK;
                }
                let ct = ctx.fn_type_idx[fidx];
                if !ctx.ty_ok[ct] { return SV_FALLBACK; }
                let cps: i64 = ctx.ty_p_start[ct];
                let cpl: i64 = ctx.ty_p_len[ct];
                let crs: i64 = ctx.ty_r_start[ct];
                let crl: i64 = ctx.ty_r_len[ct];
                if cpl > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.sig_tags, cps, cpl) {
                        return SV_FALLBACK;
                    }
                }
                if op == 0x12 {
                    let fn_cf = ctx.ctrls[0];
                    if crl != (fn_cf.r_len as i64) {
                        return SV_FALLBACK;
                    }
                    for ri in 0..crl {
                        if ctx.sig_tags[crs + ri] != ctx.blk_types[fn_cf.r_start + ri] {
                            return SV_FALLBACK;
                        }
                    }
                    vsp = cur_h;
                    cur_unreach = true;
                    ctx.ctrls[csp - 1].unreach = true;
                } else if crl > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.sig_tags, crs, crl, max_stack) {
                        return SV_FALLBACK;
                    }
                }
            },
            0x11, 0x13 => {
                if op == 0x13 {
                    if !allow_tail { return SV_FALLBACK; }
                    ctx.saw_tail = true;
                    ctx.saw_indirect_tail = true;
                }
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var ct: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    ct = v;
                }
                if pos >= end { return SV_FALLBACK; }
                let b1 = bytes[pos]; pos += 1;
                var tbl: u32 = b1;
                if b1 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b1);
                    if !ok { return SV_FALLBACK; }
                    tbl = v;
                }
                if tbl != 0 && !allow_reftypes {
                    return SV_FALLBACK;
                }
                if (tbl as i64) >= n_tables { return SV_FALLBACK; }
                if ctx.tbl_elem[tbl] != SV_FUNCREF { return SV_FALLBACK; }
                if (ct as i64) >= n_types { return SV_FALLBACK; }
                if !ctx.ty_ok[ct] { return SV_FALLBACK; }
                let idx_tag: u8 = if ctx.tbl_is64[tbl] { SV_I64 } else { SV_I32 };
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, idx_tag) {
                    return SV_FALLBACK;
                }
                let cps: i64 = ctx.ty_p_start[ct];
                let cpl: i64 = ctx.ty_p_len[ct];
                let crs: i64 = ctx.ty_r_start[ct];
                let crl: i64 = ctx.ty_r_len[ct];
                if cpl > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.sig_tags, cps, cpl) {
                        return SV_FALLBACK;
                    }
                }
                if op == 0x13 {
                    let fn_cf = ctx.ctrls[0];
                    if crl != (fn_cf.r_len as i64) {
                        return SV_FALLBACK;
                    }
                    for ri in 0..crl {
                        if ctx.sig_tags[crs + ri] != ctx.blk_types[fn_cf.r_start + ri] {
                            return SV_FALLBACK;
                        }
                    }
                    vsp = cur_h;
                    cur_unreach = true;
                    ctx.ctrls[csp - 1].unreach = true;
                } else if crl > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.sig_tags, crs, crl, max_stack) {
                        return SV_FALLBACK;
                    }
                }
            },
            0x1A => {
                if vsp > cur_h {
                    vsp -= 1;
                    if ctx.vstack[vsp] == SV_V128 { ctx.saw_v128_poly = true; }
                }
                else if !cur_unreach { return SV_FALLBACK; }
            },
            0x1B => {
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                    return SV_FALLBACK;
                }
                let t2, ok2 = sv_pop_any(ctx.vstack, vsp, cur_h, cur_unreach);
                if !ok2 { return SV_FALLBACK; }
                let t1, ok1 = sv_pop_any(ctx.vstack, vsp, cur_h, cur_unreach);
                if !ok1 { return SV_FALLBACK; }
                if t1 == SV_FUNCREF || t1 == SV_EXTERNREF || t2 == SV_FUNCREF || t2 == SV_EXTERNREF {
                    return SV_FALLBACK;
                }
                if t1 != SV_UNK && t2 != SV_UNK && t1 != t2 {
                    return SV_FALLBACK;
                }
                if t1 == SV_V128 || t2 == SV_V128 { ctx.saw_v128_poly = true; }
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = if t1 != SV_UNK { t1 } else { t2 };
                vsp += 1;
            },
            0x23 => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var idx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    idx = v;
                }
                if (idx as i64) >= n_globals { return SV_FALLBACK; }
                let gt = ctx.glob_tag[idx];
                if gt == 255 { return SV_FALLBACK; }
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = gt;
                vsp += 1;
            },
            0x24 => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var idx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    idx = v;
                }
                if (idx as i64) >= n_globals { return SV_FALLBACK; }
                if !ctx.glob_mut[idx] { return SV_FALLBACK; }
                let gt = ctx.glob_tag[idx];
                if gt == 255 { return SV_FALLBACK; }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, gt) {
                    return SV_FALLBACK;
                }
            },
            0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35 => {
                var nat: u32 = 2;
                var res: u8 = SV_I32;
                if op == 0x29 { nat = 3; res = SV_I64; }
                else if op == 0x2A { nat = 2; res = SV_F32; }
                else if op == 0x2B { nat = 3; res = SV_F64; }
                else if op == 0x2C || op == 0x2D { nat = 0; res = SV_I32; }
                else if op == 0x2E || op == 0x2F { nat = 1; res = SV_I32; }
                else if op == 0x30 || op == 0x31 { nat = 0; res = SV_I64; }
                else if op == 0x32 || op == 0x33 { nat = 1; res = SV_I64; }
                else if op == 0x34 || op == 0x35 { nat = 2; res = SV_I64; }
                let it, st = sv_read_memarg_check(bytes, pos, end, ctx, features, nat);
                if st != SV_OK { return st; }
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, it, res, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E => {
                var nat: u32 = 2;
                var vt: u8 = SV_I32;
                if op == 0x37 { nat = 3; vt = SV_I64; }
                else if op == 0x38 { nat = 2; vt = SV_F32; }
                else if op == 0x39 { nat = 3; vt = SV_F64; }
                else if op == 0x3A { nat = 0; vt = SV_I32; }
                else if op == 0x3B { nat = 1; vt = SV_I32; }
                else if op == 0x3C { nat = 0; vt = SV_I64; }
                else if op == 0x3D { nat = 1; vt = SV_I64; }
                else if op == 0x3E { nat = 2; vt = SV_I64; }
                let it, st = sv_read_memarg_check(bytes, pos, end, ctx, features, nat);
                if st != SV_OK { return st; }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, vt) {
                    return SV_FALLBACK;
                }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) {
                    return SV_FALLBACK;
                }
            },
            0x3F => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var midx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    midx = v;
                }
                if midx != 0 && !features.multi_memory {
                    return SV_FALLBACK;
                }
                if (midx as i64) >= n_mems { return SV_FALLBACK; }
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                vsp += 1;
            },
            0x40 => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var midx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    midx = v;
                }
                if midx != 0 && !features.multi_memory {
                    return SV_FALLBACK;
                }
                if (midx as i64) >= n_mems { return SV_FALLBACK; }
                let it: u8 = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, it, it, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x43 => {
                if pos + 4 > end { return SV_FALLBACK; }
                pos += 4;
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = SV_F32;
                vsp += 1;
            },
            0x44 => {
                if pos + 8 > end { return SV_FALLBACK; }
                pos += 8;
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = SV_F64;
                vsp += 1;
            },
            0x45, 0x67, 0x68, 0x69 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F,
            0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78 => {
                if vsp >= cur_h + 2 {
                    let b = ctx.vstack[vsp - 1];
                    let a = ctx.vstack[vsp - 2];
                    if (b != SV_I32 && b != 0) || (a != SV_I32 && a != 0) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp - 2] = SV_I32;
                    vsp -= 1;
                } else if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I32, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x50 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A => {
                if vsp >= cur_h + 2 {
                    let b = ctx.vstack[vsp - 1];
                    let a = ctx.vstack[vsp - 2];
                    if (b != SV_I64 && b != 0) || (a != SV_I64 && a != 0) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp - 2] = SV_I32;
                    vsp -= 1;
                } else if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F32, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x61, 0x62, 0x63, 0x64, 0x65, 0x66 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F64, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x79, 0x7A, 0x7B => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A => {
                if vsp >= cur_h + 2 {
                    let b = ctx.vstack[vsp - 1];
                    let a = ctx.vstack[vsp - 2];
                    if (b != SV_I64 && b != 0) || (a != SV_I64 && a != 0) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp - 2] = SV_I64;
                    vsp -= 1;
                } else if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, SV_I64, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90, 0x91 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F32, SV_F32, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0x99, 0x9A, 0x9B, 0x9C, 0x9D, 0x9E, 0x9F => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F64, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F64, SV_F64, max_stack) {
                    return SV_FALLBACK;
                }
            },
            0xA7 => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I32, max_stack) { return SV_FALLBACK; } },
            0xA8, 0xA9, 0xBC => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_I32, max_stack) { return SV_FALLBACK; } },
            0xAA, 0xAB => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_I32, max_stack) { return SV_FALLBACK; } },
            0xAC, 0xAD => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I64, max_stack) { return SV_FALLBACK; } },
            0xAE, 0xAF => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_I64, max_stack) { return SV_FALLBACK; } },
            0xB0, 0xB1, 0xBD => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_I64, max_stack) { return SV_FALLBACK; } },
            0xB2, 0xB3, 0xBE => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_F32, max_stack) { return SV_FALLBACK; } },
            0xB4, 0xB5 => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_F32, max_stack) { return SV_FALLBACK; } },
            0xB6 => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F32, max_stack) { return SV_FALLBACK; } },
            0xB7, 0xB8 => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_F64, max_stack) { return SV_FALLBACK; } },
            0xB9, 0xBA, 0xBF => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_F64, max_stack) { return SV_FALLBACK; } },
            0xBB => { if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F64, max_stack) { return SV_FALLBACK; } },
            0xC0, 0xC1 => {
                if !allow_signext { return SV_FALLBACK; }
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I32, max_stack) { return SV_FALLBACK; }
            },
            0xC2, 0xC3, 0xC4 => {
                if !allow_signext { return SV_FALLBACK; }
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, max_stack) { return SV_FALLBACK; }
            },
            0xFC => {
                if pos >= end { return SV_FALLBACK; }
                let sb0 = bytes[pos]; pos += 1;
                var sub: u32 = sb0;
                if sb0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, sb0);
                    if !ok { return SV_FALLBACK; }
                    sub = v;
                }
                if sub <= 7 {
                    if !allow_sat { return SV_FALLBACK; }
                    let src_t: u8 = if (sub & 2) == 0 { SV_F32 } else { SV_F64 };
                    let dst_t: u8 = if sub < 4 { SV_I32 } else { SV_I64 };
                    if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, src_t, dst_t, max_stack) {
                        return SV_FALLBACK;
                    }
                } else if sub == 8 {
                    if !allow_bulk { return SV_FALLBACK; }
                    m.saw_data_count_op = true;
                    if pos >= end { return SV_FALLBACK; }
                    let d0 = bytes[pos]; pos += 1;
                    var didx: u32 = d0;
                    if d0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, d0); if !ok { return SV_FALLBACK; } didx = v; }
                    if pos >= end { return SV_FALLBACK; }
                    let m0 = bytes[pos]; pos += 1;
                    var midx: u32 = m0;
                    if m0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, m0); if !ok { return SV_FALLBACK; } midx = v; }
                    if midx != 0 && !features.multi_memory { return SV_FALLBACK; }
                    if (didx as i64) >= n_data || (midx as i64) >= n_mems { return SV_FALLBACK; }
                    let dst_t: u8 = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, dst_t) {
                        return SV_FALLBACK;
                    }
                } else if sub == 9 {
                    if !allow_bulk { return SV_FALLBACK; }
                    m.saw_data_count_op = true;
                    if pos >= end { return SV_FALLBACK; }
                    let d0 = bytes[pos]; pos += 1;
                    var didx: u32 = d0;
                    if d0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, d0); if !ok { return SV_FALLBACK; } didx = v; }
                    if (didx as i64) >= n_data { return SV_FALLBACK; }
                } else if sub == 10 {
                    if !allow_bulk { return SV_FALLBACK; }
                    if pos >= end { return SV_FALLBACK; }
                    let d0 = bytes[pos]; pos += 1;
                    var dst_m: u32 = d0;
                    if d0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, d0); if !ok { return SV_FALLBACK; } dst_m = v; }
                    if pos >= end { return SV_FALLBACK; }
                    let s0 = bytes[pos]; pos += 1;
                    var src_m: u32 = s0;
                    if s0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, s0); if !ok { return SV_FALLBACK; } src_m = v; }
                    if (dst_m != 0 || src_m != 0) && !features.multi_memory { return SV_FALLBACK; }
                    if (dst_m as i64) >= n_mems || (src_m as i64) >= n_mems { return SV_FALLBACK; }
                    let dt: u8 = if ctx.mem_is64[dst_m] { SV_I64 } else { SV_I32 };
                    let st_m: u8 = if ctx.mem_is64[src_m] { SV_I64 } else { SV_I32 };
                    let nt: u8 = if ctx.mem_is64[dst_m] && ctx.mem_is64[src_m] { SV_I64 } else { SV_I32 };
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, nt) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, st_m) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, dt) {
                        return SV_FALLBACK;
                    }
                } else if sub == 11 {
                    if !allow_bulk { return SV_FALLBACK; }
                    if pos >= end { return SV_FALLBACK; }
                    let m0 = bytes[pos]; pos += 1;
                    var midx: u32 = m0;
                    if m0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, m0); if !ok { return SV_FALLBACK; } midx = v; }
                    if midx != 0 && !features.multi_memory { return SV_FALLBACK; }
                    if (midx as i64) >= n_mems { return SV_FALLBACK; }
                    let it: u8 = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) {
                        return SV_FALLBACK;
                    }
                } else if sub >= 19 && sub <= 22 {
                    if !allow_wide { return SV_FALLBACK; }
                    if sub <= 20 {
                        if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) {
                            return SV_FALLBACK;
                        }
                    } else {
                        if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) {
                            return SV_FALLBACK;
                        }
                    }
                    if vsp + 2 > ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 2, max_stack) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp] = SV_I64; ctx.vstack[vsp + 1] = SV_I64; vsp += 2;
                } else {
                    return SV_FALLBACK;
                }
            },
            0xFD => {
                if !allow_simd { return SV_FALLBACK; }
                if pos >= end { return SV_FALLBACK; }
                let sb0 = bytes[pos]; pos += 1;
                var sub: u32 = sb0;
                if sb0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, sb0);
                    if !ok { return SV_FALLBACK; }
                    sub = v;
                }
                if sub <= 10 || sub == 92 || sub == 93 {
                    var nat: u32 = 4;
                    if sub >= 1 && sub <= 6 { nat = 3; }
                    else if sub == 7 { nat = 0; }
                    else if sub == 8 { nat = 1; }
                    else if sub == 9 || sub == 92 { nat = 2; }
                    else if sub == 10 || sub == 93 { nat = 3; }
                    let it, st = sv_read_memarg_check(bytes, pos, end, ctx, features, nat);
                    if st != SV_OK { return st; }
                    if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, it, SV_V128, max_stack) {
                        return SV_FALLBACK;
                    }
                } else if sub == 11 {
                    let it, st = sv_read_memarg_check(bytes, pos, end, ctx, features, 4);
                    if st != SV_OK { return st; }
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) {
                        return SV_FALLBACK;
                    }
                } else if sub == 12 {
                    if pos + 16 > end { return SV_FALLBACK; }
                    pos += 16;
                    if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp] = SV_V128; vsp += 1;
                } else if sub == 13 {
                    if pos + 16 > end { return SV_FALLBACK; }
                    for k in 0..16 {
                        if bytes[pos + k] >= 32 { return SV_FALLBACK; }
                    }
                    pos += 16;
                    if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128, SV_V128, SV_V128, max_stack) {
                        return SV_FALLBACK;
                    }
                } else if sub >= 15 && sub <= 20 {
                    var st_t: u8 = SV_I32;
                    if sub == 18 { st_t = SV_I64; }
                    else if sub == 19 { st_t = SV_F32; }
                    else if sub == 20 { st_t = SV_F64; }
                    if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, st_t, SV_V128, max_stack) {
                        return SV_FALLBACK;
                    }
                } else if sub >= 21 && sub <= 34 {
                    if pos >= end { return SV_FALLBACK; }
                    let lane = bytes[pos]; pos += 1;
                    var max_lane: u8 = 16;
                    var scalar_t: u8 = SV_I32;
                    var is_replace = false;
                    if sub <= 22 { max_lane = 16; scalar_t = SV_I32; }
                    else if sub == 23 { max_lane = 16; scalar_t = SV_I32; is_replace = true; }
                    else if sub <= 25 { max_lane = 8; scalar_t = SV_I32; }
                    else if sub == 26 { max_lane = 8; scalar_t = SV_I32; is_replace = true; }
                    else if sub <= 28 { max_lane = 4; scalar_t = SV_I32; }
                    else if sub == 29 { max_lane = 2; scalar_t = SV_I64; }
                    else if sub == 30 { max_lane = 2; scalar_t = SV_I64; is_replace = true; }
                    else if sub == 31 { max_lane = 4; scalar_t = SV_F32; }
                    else if sub == 32 { max_lane = 4; scalar_t = SV_F32; is_replace = true; }
                    else if sub == 33 { max_lane = 2; scalar_t = SV_F64; }
                    else { max_lane = 2; scalar_t = SV_F64; is_replace = true; }
                    if sub == 28 { is_replace = true; }
                    if lane >= max_lane { return SV_FALLBACK; }
                    if is_replace {
                        if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128, scalar_t, SV_V128, max_stack) {
                            return SV_FALLBACK;
                        }
                    } else {
                        if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128, scalar_t, max_stack) {
                            return SV_FALLBACK;
                        }
                    }
                } else {
                    // Delegate remaining SIMD signatures and reserved codes
                    // to the full decoder and validator.
                    return SV_FALLBACK;
                }
            },
            _ => {
                return SV_FALLBACK;
            },
        }
        if vsp > ctx.stack_peak { ctx.stack_peak = vsp; }
    }
    return SV_FALLBACK;
}

fn sv_read_memarg_full(
    bytes: const u8[:],
    pos: i64&,
    end: i64,
    ctx: FastValCtx&,
    features: const wtype::FeatureSet&,
    nat_align: u32,
    out_align: u32&,
    out_mem: u32&,
    out_off: u64&,
) -> u8, u8 {
    if pos >= end { return 0, SV_FALLBACK; }
    let b0 = bytes[pos];
    pos += 1;
    var flags: u32 = b0;
    if b0 >= 0x80 {
        let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
        if !ok { return 0, SV_FALLBACK; }
        flags = v;
    }
    if flags >= 128 { return 0, SV_FALLBACK; }
    var mem_idx: u32 = 0;
    var align: u32 = flags;
    if (flags & 0x40) != 0 {
        if !features.multi_memory {
            return 0, SV_FALLBACK;
        }
        align = flags & 0x3F;
        if pos >= end { return 0, SV_FALLBACK; }
        let mb = bytes[pos];
        pos += 1;
        if mb < 0x80 { mem_idx = mb; }
        else {
            let v, ok = sv_read_u32_slow(bytes, pos, end, mb);
            if !ok { return 0, SV_FALLBACK; }
            mem_idx = v;
        }
    } else if flags >= 64 {
        return 0, SV_FALLBACK;
    }
    if pos >= end { return 0, SV_FALLBACK; }
    let ob = bytes[pos];
    pos += 1;
    var offset: u64 = ob;
    if ob >= 0x80 && !features.memory64 {
        let v, ok = sv_read_u32_slow(bytes, pos, end, ob);
        if !ok { return 0, SV_FALLBACK; }
        offset = v;
    } else if ob >= 0x80 {
        let v, ok = sv_read_u64_slow(bytes, pos, end, ob);
        if !ok { return 0, SV_FALLBACK; }
        offset = v;
    }
    if (mem_idx as i64) >= ctx.mem_is64.len {
        return 0, SV_FALLBACK;
    }
    if align > nat_align {
        return 0, SV_FALLBACK;
    }
    let is64 = ctx.mem_is64[mem_idx];
    if !is64 && offset > 0xFFFFFFFF {
        return 0, SV_FALLBACK;
    }
    out_align = align;
    out_mem = mem_idx;
    out_off = offset;
    return if is64 { SV_I64 } else { SV_I32 }, SV_OK;
}

// Leaf fast-path scanner that both streaming-validates AND emits decoded Instructions
// in a single pass for live canonical AOT bodies.
fn sv_scan_fast_decode(
    bytes: const u8[:],
    end: i64,
    locals: const u8[:],
    glob_tag: const u8[:],
    glob_mut: const bool[:],
    fn_fast_sig: const u64[:],
    vstack: u8[:],
    ctrls: FastCtrl[:],
    insns_out: wdec::Instruction[>..]&,
    mem_tag: u8,
    allow_bulk: bool,
    allow_simd: bool,
    max_ctrl: i64,
    pos: i64&,
    vsp: i64&,
    cur_h: i64&,
    cur_unreach: bool&,
    csp: i64&,
    body_insns: i64&,
    needs_restore: bool&,
    max_nest: i64&,
    peak: i64&,
) -> bool {
    let n_locals = locals.len;
    let n_globals = glob_tag.len;
    let n_funcs = fn_fast_sig.len;
    let capacity = vstack.len;
    let ctrls_cap = if ctrls.len < max_ctrl { ctrls.len } else { max_ctrl };
    var pc = pos;
    var top = vsp;
    var h = cur_h;
    var unreach = cur_unreach;
    var c = csp;
    var insns = body_insns;
    var restore = needs_restore;
    var cpeak = max_nest;
    var vpeak = peak;
    var bad = false;

    while pc + 4 < end && top + 2 < capacity {
        let code = bytes[pc];
        if unreach {
            if code == 0x0B {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                c -= 1;
                let parent = ctrls[c - 1];
                h = parent.height;
                unreach = parent.unreach;
                insns_out.push(wdec::Instruction { opcode: 0x0B, imm_kind: wdec::IMM_NONE, .. });
                pc += 1;
                insns += 1;
                continue;
            }
            if code == 0x05 {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.op != 0x04 || cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                ctrls[c - 1].op = 0x05;
                ctrls[c - 1].unreach = false;
                unreach = false;
                insns_out.push(wdec::Instruction { opcode: 0x05, imm_kind: wdec::IMM_NONE, .. });
                pc += 1;
                insns += 1;
                continue;
            }
            if code == 0x00 {
                top = h;
                insns_out.push(wdec::Instruction { opcode: 0x00, imm_kind: wdec::IMM_NONE, .. });
                pc += 1;
                insns += 1;
                continue;
            }
            break;
        }
        var ins = wdec::Instruction { opcode: code, imm_kind: wdec::IMM_NONE, .. };
        match code {
            0x20 => {
                let imm = bytes[pc + 1];
                if imm < 128 {
                    if (imm as i64) >= n_locals { bad = true; break; }
                    vstack[top] = locals[imm];
                    top += 1;
                    ins.imm_kind = wdec::IMM_INDEX;
                    ins.a = imm;
                    pc += 2;
                } else {
                    let b1 = bytes[pc + 2];
                    if b1 >= 128 { break; }
                    let idx = ((imm & 0x7F) as i64) | ((b1 as i64) << 7);
                    if idx >= n_locals { bad = true; break; }
                    vstack[top] = locals[idx];
                    top += 1;
                    ins.imm_kind = wdec::IMM_INDEX;
                    ins.a = idx as u32;
                    pc += 3;
                }
            },
            0x41 => {
                let b0 = bytes[pc + 1];
                if b0 < 128 {
                    var v: i32 = b0;
                    if (b0 & 0x40) != 0 { v -= 128; }
                    vstack[top] = SV_I32;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I32;
                    ins.a = v as! u32;
                    pc += 2;
                } else if bytes[pc + 2] < 128 {
                    let b1 = bytes[pc + 2];
                    var v: i32 = ((b0 & 0x7F) as i32) | ((b1 as i32) << 7);
                    if (b1 & 0x40) != 0 { v |= (-16384 as i32); }
                    vstack[top] = SV_I32;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I32;
                    ins.a = v as! u32;
                    pc += 3;
                } else if bytes[pc + 3] < 128 {
                    let b1 = bytes[pc + 2];
                    let b2 = bytes[pc + 3];
                    var v: i32 = ((b0 & 0x7F) as i32) | (((b1 & 0x7F) as i32) << 7) | ((b2 as i32) << 14);
                    if (b2 & 0x40) != 0 { v |= (-2097152 as i32); }
                    vstack[top] = SV_I32;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I32;
                    ins.a = v as! u32;
                    pc += 4;
                } else { break; }
            },
            0x42 => {
                let b0 = bytes[pc + 1];
                if b0 < 128 {
                    var v: i64 = b0;
                    if (b0 & 0x40) != 0 { v -= 128; }
                    vstack[top] = SV_I64;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I64;
                    ins.u64_val = v as! u64;
                    pc += 2;
                } else if bytes[pc + 2] < 128 {
                    let b1 = bytes[pc + 2];
                    var v: i64 = ((b0 & 0x7F) as i64) | ((b1 as i64) << 7);
                    if (b1 & 0x40) != 0 { v |= (-16384 as i64); }
                    vstack[top] = SV_I64;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I64;
                    ins.u64_val = v as! u64;
                    pc += 3;
                } else if bytes[pc + 3] < 128 {
                    let b1 = bytes[pc + 2];
                    let b2 = bytes[pc + 3];
                    var v: i64 = ((b0 & 0x7F) as i64) | (((b1 & 0x7F) as i64) << 7) | ((b2 as i64) << 14);
                    if (b2 & 0x40) != 0 { v |= (-2097152 as i64); }
                    vstack[top] = SV_I64;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I64;
                    ins.u64_val = v as! u64;
                    pc += 4;
                } else if bytes[pc + 4] < 128 {
                    let b1 = bytes[pc + 2];
                    let b2 = bytes[pc + 3];
                    let b3 = bytes[pc + 4];
                    var v: i64 = ((b0 & 0x7F) as i64) | (((b1 & 0x7F) as i64) << 7) | (((b2 & 0x7F) as i64) << 14) | ((b3 as i64) << 21);
                    if (b3 & 0x40) != 0 { v |= (-268435456 as i64); }
                    vstack[top] = SV_I64;
                    top += 1;
                    ins.imm_kind = wdec::IMM_I64;
                    ins.u64_val = v as! u64;
                    pc += 5;
                } else { break; }
            },
            0x10 => {
                let imm = bytes[pc + 1];
                var fidx: i64 = imm as i64;
                var adv: i64 = 2;
                if imm >= 128 {
                    let b1 = bytes[pc + 2];
                    if b1 >= 128 { break; }
                    fidx = ((imm & 0x7F) as i64) | ((b1 as i64) << 7);
                    adv = 3;
                }
                if fidx >= n_funcs { break; }
                let sig = fn_fast_sig[fidx];
                if sig == 0 { break; }
                let np = (sig & 0xF) as i64;
                if top - h < np { break; }
                let pbase = top - np;
                var ok_p = true;
                var pshift: u32 = 8;
                for k in 0..np {
                    if vstack[pbase + k] != ((sig >> pshift) & 0xF) as! u8 { ok_p = false; break; }
                    pshift += 4;
                }
                if !ok_p { break; }
                top = pbase;
                let nr = ((sig >> 4) & 0xF) as i64;
                if nr >= 1 { vstack[top] = ((sig >> 32) & 0xF) as! u8; top += 1; }
                if nr == 2 { vstack[top] = ((sig >> 36) & 0xF) as! u8; top += 1; }
                ins.imm_kind = wdec::IMM_INDEX;
                ins.a = fidx as u32;
                pc += adv;
            },
            0x21, 0x22 => {
                if top <= h { break; }
                let imm = bytes[pc + 1];
                var idx: i64 = imm as i64;
                var adv: i64 = 2;
                if imm >= 128 {
                    let b1 = bytes[pc + 2];
                    if b1 >= 128 { break; }
                    idx = ((imm & 0x7F) as i64) | ((b1 as i64) << 7);
                    adv = 3;
                }
                if idx >= n_locals || vstack[top - 1] != locals[idx] { break; }
                if code == 0x21 { top -= 1; }
                ins.imm_kind = wdec::IMM_INDEX;
                ins.a = idx as u32;
                pc += adv;
            },
            0x0B => {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                c -= 1;
                let parent = ctrls[c - 1];
                h = parent.height;
                unreach = parent.unreach;
                pc += 1;
            },
            0x02, 0x03, 0x04 => {
                let imm = bytes[pc + 1];
                if imm != 0x40 || c >= ctrls_cap { break; }
                if code == 0x04 {
                    if top <= h || vstack[top - 1] != SV_I32 { break; }
                    top -= 1;
                }
                ctrls[c] = FastCtrl {
                    op: code,
                    p_start: -1, p_len: 0,
                    r_start: -1, r_len: 0,
                    height: top as! i32,
                    unreach: false,
                };
                c += 1;
                if c > cpeak { cpeak = c; }
                h = top;
                ins.imm_kind = wdec::IMM_BLOCK;
                ins.u64_val = (-64 as i64) as! u64;
                pc += 2;
            },
            0x05 => {
                if c <= 1 { break; }
                let cf = ctrls[c - 1];
                if cf.op != 0x04 || cf.p_len != 0 || cf.r_len != 0 || top != h { break; }
                ctrls[c - 1].op = 0x05;
                ctrls[c - 1].unreach = false;
                pc += 1;
            },
            0x0C => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= c { break; }
                let target = ctrls[c - 1 - (imm as i64)];
                if (if target.op == 0x03 { target.p_len } else { target.r_len }) != 0 { break; }
                if top > (target.height as i64) { restore = true; }
                top = h;
                unreach = true;
                ctrls[c - 1].unreach = true;
                ins.imm_kind = wdec::IMM_INDEX;
                ins.a = imm;
                pc += 2;
            },
            0x0D => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= c || top <= h || vstack[top - 1] != SV_I32 { break; }
                let target = ctrls[c - 1 - (imm as i64)];
                if (if target.op == 0x03 { target.p_len } else { target.r_len }) != 0 { break; }
                top -= 1;
                if top > (target.height as i64) { restore = true; }
                ins.imm_kind = wdec::IMM_INDEX;
                ins.a = imm;
                pc += 2;
            },
            0x00 => {
                top = h;
                unreach = true;
                ctrls[c - 1].unreach = true;
                pc += 1;
            },
            0x01 => { pc += 1; },
            0x1A => {
                if top <= h || vstack[top - 1] == SV_V128 { break; }
                top -= 1;
                pc += 1;
            },
            0x1B => {
                if top < h + 3 || vstack[top - 1] != SV_I32 { break; }
                let t2 = vstack[top - 2];
                let t1 = vstack[top - 3];
                if t1 != t2 || t1 == SV_V128 || t1 == SV_FUNCREF || t1 == SV_EXTERNREF || t1 == SV_UNK { break; }
                top -= 2;
                pc += 1;
            },
            0x23 => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= n_globals { break; }
                let gt = glob_tag[imm];
                if gt == 255 { break; }
                vstack[top] = gt;
                top += 1;
                ins.imm_kind = wdec::IMM_INDEX;
                ins.a = imm;
                pc += 2;
            },
            0x24 => {
                let imm = bytes[pc + 1];
                if imm >= 128 || (imm as i64) >= n_globals || !glob_mut[imm] || top <= h { break; }
                let gt = glob_tag[imm];
                if gt == 255 || vstack[top - 1] != gt { break; }
                top -= 1;
                ins.imm_kind = wdec::IMM_INDEX;
                ins.a = imm;
                pc += 2;
            },
            0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78 => {
                if top < h + 2 || vstack[top - 1] != SV_I32 || vstack[top - 2] != SV_I32 { break; }
                top -= 1;
                pc += 1;
            },
            0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A => {
                if top < h + 2 || vstack[top - 1] != SV_I64 || vstack[top - 2] != SV_I64 { break; }
                top -= 1;
                pc += 1;
            },
            0x45 => {
                if top <= h || vstack[top - 1] != SV_I32 { break; }
                pc += 1;
            },
            0x50 => {
                if top <= h || vstack[top - 1] != SV_I64 { break; }
                vstack[top - 1] = SV_I32;
                pc += 1;
            },
            0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F => {
                if top < h + 2 || vstack[top - 1] != SV_I32 || vstack[top - 2] != SV_I32 { break; }
                top -= 1;
                pc += 1;
            },
            0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A => {
                if top < h + 2 || vstack[top - 1] != SV_I64 || vstack[top - 2] != SV_I64 { break; }
                vstack[top - 2] = SV_I32;
                top -= 1;
                pc += 1;
            },
            0xA7 => {
                if top <= h || vstack[top - 1] != SV_I64 { break; }
                vstack[top - 1] = SV_I32;
                pc += 1;
            },
            0xAC, 0xAD => {
                if top <= h || vstack[top - 1] != SV_I32 { break; }
                vstack[top - 1] = SV_I64;
                pc += 1;
            },
            0x28, 0x29 => {
                let imm = bytes[pc + 1];
                if imm > code - 0x26 || top <= h || vstack[top - 1] != mem_tag { break; }
                let o0 = bytes[pc + 2];
                var off_v: u64 = o0;
                var adv: i64 = 3;
                if o0 >= 128 {
                    let o1 = bytes[pc + 3];
                    if o1 >= 128 { break; }
                    off_v = ((o0 & 0x7F) as u64) | ((o1 as u64) << 7);
                    adv = 4;
                }
                vstack[top - 1] = if code == 0x29 { SV_I64 } else { SV_I32 };
                ins.imm_kind = wdec::IMM_MEMARG;
                ins.a = imm;
                ins.u64_val = off_v;
                pc += adv;
            },
            0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35 => {
                let imm = bytes[pc + 1];
                let nat: u8 = if code == 0x34 || code == 0x35 { 2 }
                    else if code == 0x2E || code == 0x2F || code == 0x32 || code == 0x33 { 1 }
                    else { 0 };
                if imm > nat || top <= h || vstack[top - 1] != mem_tag { break; }
                let o0 = bytes[pc + 2];
                var off_v: u64 = o0;
                var adv: i64 = 3;
                if o0 >= 128 {
                    let o1 = bytes[pc + 3];
                    if o1 >= 128 { break; }
                    off_v = ((o0 & 0x7F) as u64) | ((o1 as u64) << 7);
                    adv = 4;
                }
                vstack[top - 1] = if code >= 0x30 { SV_I64 } else { SV_I32 };
                ins.imm_kind = wdec::IMM_MEMARG;
                ins.a = imm;
                ins.u64_val = off_v;
                pc += adv;
            },
            0x36, 0x37, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E => {
                let imm = bytes[pc + 1];
                let t: u8 = if code == 0x37 || code >= 0x3C { SV_I64 } else { SV_I32 };
                let align: u8 = if code == 0x37 { 3 }
                    else if code == 0x36 || code == 0x3E { 2 }
                    else if code == 0x3B || code == 0x3D { 1 }
                    else { 0 };
                if imm > align || top < h + 2 || vstack[top - 1] != t || vstack[top - 2] != mem_tag { break; }
                let o0 = bytes[pc + 2];
                var off_v: u64 = o0;
                var adv: i64 = 3;
                if o0 >= 128 {
                    let o1 = bytes[pc + 3];
                    if o1 >= 128 { break; }
                    off_v = ((o0 & 0x7F) as u64) | ((o1 as u64) << 7);
                    adv = 4;
                }
                top -= 2;
                ins.imm_kind = wdec::IMM_MEMARG;
                ins.a = imm;
                ins.u64_val = off_v;
                pc += adv;
            },
            0xFC => {
                if !allow_bulk || mem_tag == 255 { break; }
                let imm = bytes[pc + 1];
                if imm == 10 && bytes[pc + 2] == 0 && bytes[pc + 3] == 0 {
                    if top < h + 3 || vstack[top - 1] != mem_tag || vstack[top - 2] != mem_tag || vstack[top - 3] != mem_tag { break; }
                    top -= 3;
                    ins.opcode = 0xFC0A;
                    ins.imm_kind = wdec::IMM_PAIR;
                    pc += 4;
                } else if imm == 11 && bytes[pc + 2] == 0 {
                    if top < h + 3 || vstack[top - 1] != mem_tag || vstack[top - 2] != SV_I32 || vstack[top - 3] != mem_tag { break; }
                    top -= 3;
                    ins.opcode = 0xFC0B;
                    ins.imm_kind = wdec::IMM_INDEX;
                    pc += 3;
                } else { break; }
            },
            0xFD => {
                if !allow_simd { break; }
                let imm = bytes[pc + 1];
                if imm == 29 {
                    if top <= h || vstack[top - 1] != SV_V128 || bytes[pc + 2] >= 2 { break; }
                    vstack[top - 1] = SV_I64;
                    ins.opcode = 0xFD1D;
                    ins.imm_kind = wdec::IMM_INDEX;
                    ins.a = bytes[pc + 2];
                    pc += 3;
                } else if imm == 0 {
                    if bytes[pc + 2] > 4 || top <= h || vstack[top - 1] != mem_tag { break; }
                    let o0 = bytes[pc + 3];
                    var off_v: u64 = o0;
                    var adv: i64 = 4;
                    if o0 >= 128 {
                        if pc + 5 > end || bytes[pc + 4] >= 128 { break; }
                        off_v = ((o0 & 0x7F) as u64) | ((bytes[pc + 4] as u64) << 7);
                        adv = 5;
                    }
                    vstack[top - 1] = SV_V128;
                    ins.opcode = 0xFD00;
                    ins.imm_kind = wdec::IMM_MEMARG;
                    ins.a = bytes[pc + 2];
                    ins.u64_val = off_v;
                    pc += adv;
                } else if imm == 11 {
                    if bytes[pc + 2] > 4 || top < h + 2 || vstack[top - 1] != SV_V128 || vstack[top - 2] != mem_tag { break; }
                    let o0 = bytes[pc + 3];
                    var off_v: u64 = o0;
                    var adv: i64 = 4;
                    if o0 >= 128 {
                        if pc + 5 > end || bytes[pc + 4] >= 128 { break; }
                        off_v = ((o0 & 0x7F) as u64) | ((bytes[pc + 4] as u64) << 7);
                        adv = 5;
                    }
                    top -= 2;
                    ins.opcode = 0xFD0B;
                    ins.imm_kind = wdec::IMM_MEMARG;
                    ins.a = bytes[pc + 2];
                    ins.u64_val = off_v;
                    pc += adv;
                } else if imm == 12 {
                    if pc + 18 > end { break; }
                    vstack[top] = SV_V128;
                    top += 1;
                    ins.opcode = 0xFD0C;
                    ins.imm_kind = wdec::IMM_BYTES16;
                    ins.u64_val = binary::u64le(bytes, pc + 2);
                    ins.u64_val2 = binary::u64le(bytes, pc + 10);
                    pc += 18;
                } else if imm == 18 {
                    if top <= h || vstack[top - 1] != SV_I64 { break; }
                    vstack[top - 1] = SV_V128;
                    ins.opcode = 0xFD12;
                    pc += 2;
                } else if imm == 30 {
                    if bytes[pc + 2] >= 2 || top < h + 2 || vstack[top - 1] != SV_I64 || vstack[top - 2] != SV_V128 { break; }
                    top -= 1;
                    ins.opcode = 0xFD1E;
                    ins.imm_kind = wdec::IMM_INDEX;
                    ins.a = bytes[pc + 2];
                    pc += 3;
                } else { break; }
            },
            _ => { break; },
        }
        insns_out.push(ins);
        if top > vpeak { vpeak = top; }
        insns += 1;
    }
    pos = pc;
    vsp = top;
    cur_h = h;
    cur_unreach = unreach;
    csp = c;
    body_insns = insns;
    needs_restore = restore;
    max_nest = cpeak;
    peak = vpeak;
    return !bad;
}

// Single-pass fused streaming validation + Instruction decode for live AOT bodies.
// On SV_OK (and !ctx.saw_tail && !m.saw_data_count_op), m.local_types, m.insns,
// m.u32_pool, and m.bodies[bi] are fully populated and identical to decode_single_body_into.
fn sv_validate_and_decode_body(
    bytes: const u8[:],
    m: wdec::Module&,
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    bi: i64,
    ctx: FastValCtx&,
    total_locals: i64&,
    total_insns: i64&,
) -> u8 {
    let tidx = m.functions[bi];
    if !ctx.ty_ok[tidx] { return SV_FALLBACK; }

    let sp = m.bodies[bi].body_span;
    var pos: i64 = sp.start;
    let end: i64 = sp.end;

    ctx.locals.clear();
    ctx.blk_types.clear();
    ctx.needs_stack_restore = false;
    ctx.has_deep_return = false;
    ctx.saw_tail = false;
    ctx.saw_indirect_tail = false;
    ctx.saw_v128_poly = false;
    ctx.stack_peak = 0;
    ctx.maximum_nesting = 1;

    let p_start: i64 = ctx.ty_p_start[tidx];
    let p_len: i64 = ctx.ty_p_len[tidx];
    let r_start: i64 = ctx.ty_r_start[tidx];
    let r_len: i64 = ctx.ty_r_len[tidx];
    for i in 0..p_len {
        ctx.locals.push(ctx.sig_tags[p_start + i]);
    }

    if pos >= end { return SV_FALLBACK; }
    let lb0 = bytes[pos]; pos += 1;
    var n_decls: u32 = lb0;
    if lb0 >= 0x80 {
        let v, ok = sv_read_u32_slow(bytes, pos, end, lb0);
        if !ok { return SV_FALLBACK; }
        n_decls = v;
    }
    let locs_start = m.local_types.len;
    var fn_locals: i64 = 0;
    for _ in 0..n_decls {
        if pos >= end { return SV_FALLBACK; }
        let cb0 = bytes[pos]; pos += 1;
        var cnt_u32: u32 = cb0;
        if cb0 >= 0x80 {
            let v, ok = sv_read_u32_slow(bytes, pos, end, cb0);
            if !ok { return SV_FALLBACK; }
            cnt_u32 = v;
        }
        if pos >= end { return SV_FALLBACK; }
        let tb = bytes[pos];
        var tag: u8 = 0;
        var vt = wtype::vt_i32();
        if tb == 0x7F { tag = SV_I32; pos += 1; }
        else if tb == 0x7E { tag = SV_I64; vt = wtype::vt_i64(); pos += 1; }
        else if tb == 0x7D { tag = SV_F32; vt = wtype::vt_f32(); pos += 1; }
        else if tb == 0x7C { tag = SV_F64; vt = wtype::vt_f64(); pos += 1; }
        else if tb == 0x7B {
            if !features.simd128 { return SV_FALLBACK; }
            tag = SV_V128; vt = wtype::vt_v128(); pos += 1;
        } else if tb == 0x70 {
            if !features.reference_types { return SV_FALLBACK; }
            tag = SV_FUNCREF; vt = wtype::vt_funcref(); pos += 1;
        } else if tb == 0x6F {
            if !features.reference_types { return SV_FALLBACK; }
            tag = SV_EXTERNREF; vt = wtype::vt_externref(); pos += 1;
        } else {
            return SV_FALLBACK;
        }
        let cnt: i64 = cnt_u32;
        fn_locals += cnt;
        if fn_locals > limits.max_locals || total_locals + fn_locals > limits.max_total_locals {
            return SV_FALLBACK;
        }
        for _ in 0..cnt {
            ctx.locals.push(tag);
            m.local_types.push(vt);
        }
    }
    m.bodies[bi].locals_start = locs_start;
    m.bodies[bi].locals_len = fn_locals;

    let frs = ctx.blk_types.len as! i32;
    for i in 0..r_len { ctx.blk_types.push(ctx.sig_tags[r_start + i]); }
    if ctx.ctrls.len == 0 { ctx.ctrls.resize(256, FastCtrl {}); }
    ctx.ctrls[0] = FastCtrl {
        op: 0,
        p_start: frs, p_len: 0,
        r_start: frs, r_len: r_len as! i32,
        height: 0,
        unreach: false,
    };
    var csp: i64 = 1;

    let max_stack = limits.max_stack_height;
    let max_ctrl = limits.max_stack_height;
    let max_insns = limits.max_instructions;
    let n_locals = ctx.locals.len;
    let n_globals = ctx.glob_tag.len;
    let n_funcs = ctx.fn_type_idx.len;
    let n_tables = ctx.tbl_is64.len;
    let n_mems = ctx.mem_is64.len;
    let n_types = ctx.ty_ok.len;
    let n_data = m.data.len;
    let allow_simd = features.simd128;
    let allow_bulk = features.bulk_memory;
    let allow_signext = features.sign_extension;
    let allow_sat = features.saturating_float_to_int;
    let allow_reftypes = features.reference_types;
    let allow_tail = features.tail_call;
    let allow_multival = features.multi_value;
    let allow_wide = features.wide_arithmetic;

    let insns_start = m.insns.len;
    var vsp: i64 = 0;
    var cur_h: i64 = 0;
    var cur_unreach = false;
    var body_insns: i64 = 0;
    var body_imms: i64 = 0;

    let mem_tag: u8 = if n_mems == 0 { 255 } else if ctx.mem_is64[0] { SV_I64 } else { SV_I32 };
    let locals: const u8[:] = ctx.locals;
    let glob_tag: const u8[:] = ctx.glob_tag;
    let glob_mut: const bool[:] = ctx.glob_mut;
    let fn_fast_sig: const u64[:] = ctx.fn_fast_sig;
    while pos < end {
        if !sv_scan_fast_decode(
            bytes, end, locals, glob_tag, glob_mut, fn_fast_sig, ctx.vstack, ctx.ctrls, m.insns,
            mem_tag, allow_bulk, allow_simd, max_ctrl,
            pos, vsp, cur_h, cur_unreach, csp, body_insns, ctx.needs_stack_restore,
            ctx.maximum_nesting, ctx.stack_peak,
        ) { return SV_FALLBACK; }
        if pos >= end { return SV_FALLBACK; }
        let op = bytes[pos];
        pos += 1;
        body_insns += 1;
        if total_insns + body_insns > max_insns {
            return SV_FALLBACK;
        }

        if op >= 0x20 && op <= 0x22 {
            if pos >= end { return SV_FALLBACK; }
            let b0 = bytes[pos]; pos += 1;
            var idx: u32 = b0;
            if b0 >= 0x80 {
                let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                if !ok { return SV_FALLBACK; }
                idx = v;
            }
            if (idx as i64) >= n_locals { return SV_FALLBACK; }
            let tag = locals[idx];
            if op != 0x20 {
                if vsp > cur_h {
                    vsp -= 1;
                    let top = ctx.vstack[vsp];
                    if top != tag && top != SV_UNK {
                        return SV_FALLBACK;
                    }
                } else if !cur_unreach {
                    return SV_FALLBACK;
                }
            }
            if op != 0x21 {
                if vsp >= ctx.vstack.len {
                    if !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) { return SV_FALLBACK; }
                }
                ctx.vstack[vsp] = tag;
                vsp += 1;
                if vsp > ctx.stack_peak { ctx.stack_peak = vsp; }
            }
            m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_INDEX, a: idx, .. });
            continue;
        }
        if op == 0x41 || op == 0x42 {
            if pos >= end { return SV_FALLBACK; }
            let b0 = bytes[pos]; pos += 1;
            var sval: i64 = 0;
            if b0 < 0x80 {
                sval = b0;
                if (b0 & 0x40) != 0 { sval -= 128; }
            } else {
                let v, ok = sv_skip_signed_slow(bytes, pos, end, if op == 0x41 { 32 } else { 64 }, b0);
                if !ok { return SV_FALLBACK; }
                sval = v;
            }
            if vsp >= ctx.vstack.len {
                if !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) { return SV_FALLBACK; }
            }
            if op == 0x41 {
                ctx.vstack[vsp] = SV_I32;
                m.insns.push(wdec::Instruction { opcode: 0x41, imm_kind: wdec::IMM_I32, a: (sval as! i32) as! u32, .. });
            } else {
                ctx.vstack[vsp] = SV_I64;
                m.insns.push(wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: sval as! u64, .. });
            }
            vsp += 1;
            if vsp > ctx.stack_peak { ctx.stack_peak = vsp; }
            continue;
        }

        match op {
            0x00 => {
                vsp = cur_h;
                cur_unreach = true;
                ctx.ctrls[csp - 1].unreach = true;
                m.insns.push(wdec::Instruction { opcode: 0x00, imm_kind: wdec::IMM_NONE, .. });
            },
            0x01 => {
                m.insns.push(wdec::Instruction { opcode: 0x01, imm_kind: wdec::IMM_NONE, .. });
            },
            0x02, 0x03, 0x04 => {
                if op == 0x04 {
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                        return SV_FALLBACK;
                    }
                }
                if csp >= max_ctrl {
                    return SV_FALLBACK;
                }
                if csp >= ctx.ctrls.len {
                    let nc = ctx.ctrls.len * 2;
                    ctx.ctrls.resize(if nc > max_ctrl { max_ctrl } else { nc }, FastCtrl {});
                }
                if pos >= end { return SV_FALLBACK; }
                let bt0 = bytes[pos];
                var bps = ctx.blk_types.len as! i32;
                var bpl: i32 = 0;
                var brs = bps;
                var brl: i32 = 0;
                var bt_enc: i64 = -64;
                if bt0 == 0x40 {
                    pos += 1; bt_enc = -64;
                } else if bt0 == 0x7F {
                    pos += 1; ctx.blk_types.push(SV_I32); brl = 1; bt_enc = -1;
                } else if bt0 == 0x7E {
                    pos += 1; ctx.blk_types.push(SV_I64); brl = 1; bt_enc = -2;
                } else if bt0 == 0x7D {
                    pos += 1; ctx.blk_types.push(SV_F32); brl = 1; bt_enc = -3;
                } else if bt0 == 0x7C {
                    pos += 1; ctx.blk_types.push(SV_F64); brl = 1; bt_enc = -4;
                } else if bt0 == 0x7B {
                    if !allow_simd { return SV_FALLBACK; }
                    pos += 1; ctx.blk_types.push(SV_V128); brl = 1; bt_enc = -5;
                } else if bt0 == 0x70 {
                    if !allow_reftypes { return SV_FALLBACK; }
                    pos += 1; ctx.blk_types.push(SV_FUNCREF); brl = 1; bt_enc = -16;
                } else if bt0 == 0x6F {
                    if !allow_reftypes { return SV_FALLBACK; }
                    pos += 1; ctx.blk_types.push(SV_EXTERNREF); brl = 1; bt_enc = -17;
                } else if bt0 == 0x63 || bt0 == 0x64 {
                    return SV_FALLBACK;
                } else {
                    pos += 1;
                    var bt_i64: i64 = 0;
                    if bt0 < 0x80 {
                        bt_i64 = if bt0 < 0x40 { bt0 as i64 } else { (bt0 as i64) - 128 };
                    } else {
                        let v, ok = sv_skip_signed_slow(bytes, pos, end, 33, bt0);
                        if !ok { return SV_FALLBACK; }
                        bt_i64 = v;
                    }
                    if bt_i64 < 0 { return SV_FALLBACK; }
                    if !allow_multival {
                        return SV_FALLBACK;
                    }
                    if bt_i64 >= n_types {
                        return SV_FALLBACK;
                    }
                    if !ctx.ty_ok[bt_i64] { return SV_FALLBACK; }
                    bt_enc = bt_i64;
                    let tps: i64 = ctx.ty_p_start[bt_i64];
                    let tpl: i64 = ctx.ty_p_len[bt_i64];
                    let trs: i64 = ctx.ty_r_start[bt_i64];
                    let trl: i64 = ctx.ty_r_len[bt_i64];
                    for k in 0..tpl { ctx.blk_types.push(ctx.sig_tags[tps + k]); }
                    brs = ctx.blk_types.len as! i32;
                    for k in 0..trl { ctx.blk_types.push(ctx.sig_tags[trs + k]); }
                    bpl = tpl as! i32;
                    brl = trl as! i32;
                }
                if bpl > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, bps, bpl) {
                        return SV_FALLBACK;
                    }
                }
                let nh = vsp;
                ctx.ctrls[csp] = FastCtrl {
                    op: op,
                    p_start: bps, p_len: bpl,
                    r_start: brs, r_len: brl,
                    height: nh as! i32,
                    unreach: false,
                };
                csp += 1;
                if csp > ctx.maximum_nesting { ctx.maximum_nesting = csp; }
                cur_h = nh;
                cur_unreach = false;
                if bpl > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, bps, bpl, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_BLOCK, u64_val: bt_enc as! u64, .. });
            },
            0x05 => {
                let ci = csp - 1;
                let cf = ctx.ctrls[ci];
                if cf.op != 0x04 {
                    return SV_FALLBACK;
                }
                if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, cf.r_start, cf.r_len) {
                    return SV_FALLBACK;
                }
                if vsp != cur_h {
                    return SV_FALLBACK;
                }
                ctx.ctrls[ci].op = 0x05;
                ctx.ctrls[ci].unreach = false;
                cur_unreach = false;
                if cf.p_len > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, cf.p_start, cf.p_len, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                m.insns.push(wdec::Instruction { opcode: 0x05, imm_kind: wdec::IMM_NONE, .. });
            },
            0x0B => {
                csp -= 1;
                let cf = ctx.ctrls[csp];
                if cf.op == 0x04 {
                    if cf.p_len != cf.r_len {
                        return SV_FALLBACK;
                    }
                    for k in 0..cf.p_len {
                        if ctx.blk_types[cf.p_start + k] != ctx.blk_types[cf.r_start + k] {
                            return SV_FALLBACK;
                        }
                    }
                }
                if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, cf.r_start, cf.r_len) {
                    return SV_FALLBACK;
                }
                if vsp != cur_h {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: 0x0B, imm_kind: wdec::IMM_NONE, .. });
                if csp == 0 {
                    if pos != end {
                        return SV_FALLBACK;
                    }
                    m.bodies[bi].insns_start = insns_start;
                    m.bodies[bi].insns_len = m.insns.len - insns_start;
                    total_locals += fn_locals;
                    total_insns += body_insns;
                    return SV_OK;
                }
                let parent = ctx.ctrls[csp - 1];
                cur_h = parent.height;
                cur_unreach = parent.unreach;
                if cf.r_len > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, cf.r_start, cf.r_len, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                if cf.p_start >= 0 { ctx.blk_types.resize(cf.p_start, 0); }
            },
            0x0C, 0x0D => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var depth: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    depth = v;
                }
                if (depth as i64) >= csp {
                    return SV_FALLBACK;
                }
                if op == 0x0D {
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                        return SV_FALLBACK;
                    }
                }
                let target = ctx.ctrls[csp - 1 - (depth as i64)];
                let ls: i64 = if target.op == 0x03 { target.p_start } else { target.r_start };
                let ll: i64 = if target.op == 0x03 { target.p_len } else { target.r_len };
                if ll > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, ls, ll) {
                        return SV_FALLBACK;
                    }
                }
                if vsp > (target.height as i64) { ctx.needs_stack_restore = true; }
                if op == 0x0C {
                    vsp = cur_h;
                    cur_unreach = true;
                    ctx.ctrls[csp - 1].unreach = true;
                } else if ll > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.blk_types, ls, ll, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_INDEX, a: depth, .. });
            },
            0x0E => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var n_lbls: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    n_lbls = v;
                }
                body_imms += n_lbls as i64;
                if body_imms > limits.max_instructions {
                    return SV_FALLBACK;
                }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                    return SV_FALLBACK;
                }
                let pstart = m.u32_pool.len;
                var k: u32 = 0;
                while k < n_lbls {
                    if pos >= end { return SV_FALLBACK; }
                    let lb = bytes[pos]; pos += 1;
                    var ld: u32 = lb;
                    if lb >= 0x80 {
                        let v, ok = sv_read_u32_slow(bytes, pos, end, lb);
                        if !ok { return SV_FALLBACK; }
                        ld = v;
                    }
                    m.u32_pool.push(ld);
                    k += 1;
                }
                if pos >= end { return SV_FALLBACK; }
                let db = bytes[pos]; pos += 1;
                var def_d: u32 = db;
                if db >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, db);
                    if !ok { return SV_FALLBACK; }
                    def_d = v;
                }
                if (def_d as i64) >= csp {
                    return SV_FALLBACK;
                }
                let def_t = ctx.ctrls[csp - 1 - (def_d as i64)];
                let dls: i64 = if def_t.op == 0x03 { def_t.p_start } else { def_t.r_start };
                let dll: i64 = if def_t.op == 0x03 { def_t.p_len } else { def_t.r_len };
                for ki in 0..(n_lbls as i64) {
                    let ld = m.u32_pool[pstart + ki];
                    if (ld as i64) >= csp {
                        return SV_FALLBACK;
                    }
                    let lt = ctx.ctrls[csp - 1 - (ld as i64)];
                    let tls: i64 = if lt.op == 0x03 { lt.p_start } else { lt.r_start };
                    let tll: i64 = if lt.op == 0x03 { lt.p_len } else { lt.r_len };
                    if tll != dll { return SV_FALLBACK; }
                    if vsp > (lt.height as i64) + tll { ctx.needs_stack_restore = true; }
                    for ti in 0..dll {
                        if ctx.blk_types[tls + ti] != ctx.blk_types[dls + ti] {
                            return SV_FALLBACK;
                        }
                    }
                }
                if vsp > (def_t.height as i64) + dll { ctx.needs_stack_restore = true; }
                if dll > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, dls, dll) {
                        return SV_FALLBACK;
                    }
                }
                vsp = cur_h;
                cur_unreach = true;
                ctx.ctrls[csp - 1].unreach = true;
                var bt_ins = wdec::Instruction { opcode: 0x0E, imm_kind: wdec::IMM_BR_TABLE, b: def_d, .. };
                wdec::set_pool(bt_ins, pstart, n_lbls as i64);
                m.insns.push(bt_ins);
            },
            0x0F => {
                let fn_cf = ctx.ctrls[0];
                if fn_cf.r_len > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.blk_types, fn_cf.r_start, fn_cf.r_len) {
                        return SV_FALLBACK;
                    }
                }
                if vsp > 0 { ctx.has_deep_return = true; }
                vsp = cur_h;
                cur_unreach = true;
                ctx.ctrls[csp - 1].unreach = true;
                m.insns.push(wdec::Instruction { opcode: 0x0F, imm_kind: wdec::IMM_NONE, .. });
            },
            0x10, 0x12 => {
                if op == 0x12 && !allow_tail { return SV_FALLBACK; }
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var fidx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    fidx = v;
                }
                if (fidx as i64) >= n_funcs {
                    return SV_FALLBACK;
                }
                let ct = ctx.fn_type_idx[fidx];
                if !ctx.ty_ok[ct] { return SV_FALLBACK; }
                let cps: i64 = ctx.ty_p_start[ct];
                let cpl: i64 = ctx.ty_p_len[ct];
                let crs: i64 = ctx.ty_r_start[ct];
                let crl: i64 = ctx.ty_r_len[ct];
                if cpl > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.sig_tags, cps, cpl) {
                        return SV_FALLBACK;
                    }
                }
                if op == 0x12 {
                    let fn_cf = ctx.ctrls[0];
                    if crl != (fn_cf.r_len as i64) {
                        return SV_FALLBACK;
                    }
                    for ri in 0..crl {
                        if ctx.sig_tags[crs + ri] != ctx.blk_types[fn_cf.r_start + ri] {
                            return SV_FALLBACK;
                        }
                    }
                    vsp = cur_h;
                    cur_unreach = true;
                    ctx.ctrls[csp - 1].unreach = true;
                } else if crl > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.sig_tags, crs, crl, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                if op == 0x12 && wdec::splits_host_tail(m, fidx) {
                    m.insns.push(wdec::Instruction { opcode: 0x10, imm_kind: wdec::IMM_INDEX, a: fidx, .. });
                    m.insns.push(wdec::Instruction { opcode: 0x0F, imm_kind: wdec::IMM_NONE, .. });
                } else {
                    if op == 0x12 { ctx.saw_tail = true; }
                    m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_INDEX, a: fidx, .. });
                }
            },
            0x11, 0x13 => {
                if op == 0x13 {
                    if !allow_tail { return SV_FALLBACK; }
                    ctx.saw_tail = true;
                    ctx.saw_indirect_tail = true;
                }
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var ct: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    ct = v;
                }
                if pos >= end { return SV_FALLBACK; }
                let b1 = bytes[pos]; pos += 1;
                var tbl: u32 = b1;
                if b1 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b1);
                    if !ok { return SV_FALLBACK; }
                    tbl = v;
                }
                if tbl != 0 && !allow_reftypes {
                    return SV_FALLBACK;
                }
                if (tbl as i64) >= n_tables { return SV_FALLBACK; }
                if ctx.tbl_elem[tbl] != SV_FUNCREF { return SV_FALLBACK; }
                if (ct as i64) >= n_types { return SV_FALLBACK; }
                if !ctx.ty_ok[ct] { return SV_FALLBACK; }
                let idx_tag: u8 = if ctx.tbl_is64[tbl] { SV_I64 } else { SV_I32 };
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, idx_tag) {
                    return SV_FALLBACK;
                }
                let cps: i64 = ctx.ty_p_start[ct];
                let cpl: i64 = ctx.ty_p_len[ct];
                let crs: i64 = ctx.ty_r_start[ct];
                let crl: i64 = ctx.ty_r_len[ct];
                if cpl > 0 {
                    if !sv_pop_tags(ctx.vstack, vsp, cur_h, cur_unreach, ctx.sig_tags, cps, cpl) {
                        return SV_FALLBACK;
                    }
                }
                if op == 0x13 {
                    let fn_cf = ctx.ctrls[0];
                    if crl != (fn_cf.r_len as i64) {
                        return SV_FALLBACK;
                    }
                    for ri in 0..crl {
                        if ctx.sig_tags[crs + ri] != ctx.blk_types[fn_cf.r_start + ri] {
                            return SV_FALLBACK;
                        }
                    }
                    vsp = cur_h;
                    cur_unreach = true;
                    ctx.ctrls[csp - 1].unreach = true;
                } else if crl > 0 {
                    if !sv_push_tags(ctx.vstack, vsp, ctx.sig_tags, crs, crl, max_stack) {
                        return SV_FALLBACK;
                    }
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_PAIR, a: ct, b: tbl, .. });
            },
            0x1A => {
                if vsp > cur_h {
                    vsp -= 1;
                    if ctx.vstack[vsp] == SV_V128 { ctx.saw_v128_poly = true; }
                }
                else if !cur_unreach { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: 0x1A, imm_kind: wdec::IMM_NONE, .. });
            },
            0x1B => {
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) {
                    return SV_FALLBACK;
                }
                let t2, ok2 = sv_pop_any(ctx.vstack, vsp, cur_h, cur_unreach);
                if !ok2 { return SV_FALLBACK; }
                let t1, ok1 = sv_pop_any(ctx.vstack, vsp, cur_h, cur_unreach);
                if !ok1 { return SV_FALLBACK; }
                if t1 == SV_FUNCREF || t1 == SV_EXTERNREF || t2 == SV_FUNCREF || t2 == SV_EXTERNREF {
                    return SV_FALLBACK;
                }
                if t1 != SV_UNK && t2 != SV_UNK && t1 != t2 {
                    return SV_FALLBACK;
                }
                if t1 == SV_V128 || t2 == SV_V128 { ctx.saw_v128_poly = true; }
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = if t1 != SV_UNK { t1 } else { t2 };
                vsp += 1;
                m.insns.push(wdec::Instruction { opcode: 0x1B, imm_kind: wdec::IMM_NONE, .. });
            },
            0x23 => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var idx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    idx = v;
                }
                if (idx as i64) >= n_globals { return SV_FALLBACK; }
                let gt = ctx.glob_tag[idx];
                if gt == 255 { return SV_FALLBACK; }
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = gt;
                vsp += 1;
                m.insns.push(wdec::Instruction { opcode: 0x23, imm_kind: wdec::IMM_INDEX, a: idx, .. });
            },
            0x24 => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var idx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    idx = v;
                }
                if (idx as i64) >= n_globals { return SV_FALLBACK; }
                if !ctx.glob_mut[idx] { return SV_FALLBACK; }
                let gt = ctx.glob_tag[idx];
                if gt == 255 { return SV_FALLBACK; }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, gt) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: 0x24, imm_kind: wdec::IMM_INDEX, a: idx, .. });
            },
            0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35 => {
                var nat: u32 = 2;
                var res: u8 = SV_I32;
                if op == 0x29 { nat = 3; res = SV_I64; }
                else if op == 0x2A { nat = 2; res = SV_F32; }
                else if op == 0x2B { nat = 3; res = SV_F64; }
                else if op == 0x2C || op == 0x2D { nat = 0; res = SV_I32; }
                else if op == 0x2E || op == 0x2F { nat = 1; res = SV_I32; }
                else if op == 0x30 || op == 0x31 { nat = 0; res = SV_I64; }
                else if op == 0x32 || op == 0x33 { nat = 1; res = SV_I64; }
                else if op == 0x34 || op == 0x35 { nat = 2; res = SV_I64; }
                var ma: u32 = 0; var mm: u32 = 0; var mo: u64 = 0;
                let it, st = sv_read_memarg_full(bytes, pos, end, ctx, features, nat, ma, mm, mo);
                if st != SV_OK { return st; }
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, it, res, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_MEMARG, a: ma, b: mm, u64_val: mo, .. });
            },
            0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E => {
                var nat: u32 = 2;
                var vt: u8 = SV_I32;
                if op == 0x37 { nat = 3; vt = SV_I64; }
                else if op == 0x38 { nat = 2; vt = SV_F32; }
                else if op == 0x39 { nat = 3; vt = SV_F64; }
                else if op == 0x3A { nat = 0; vt = SV_I32; }
                else if op == 0x3B { nat = 1; vt = SV_I32; }
                else if op == 0x3C { nat = 0; vt = SV_I64; }
                else if op == 0x3D { nat = 1; vt = SV_I64; }
                else if op == 0x3E { nat = 2; vt = SV_I64; }
                var ma: u32 = 0; var mm: u32 = 0; var mo: u64 = 0;
                let it, st = sv_read_memarg_full(bytes, pos, end, ctx, features, nat, ma, mm, mo);
                if st != SV_OK { return st; }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, vt) {
                    return SV_FALLBACK;
                }
                if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_MEMARG, a: ma, b: mm, u64_val: mo, .. });
            },
            0x3F => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var midx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    midx = v;
                }
                if midx != 0 && !features.multi_memory {
                    return SV_FALLBACK;
                }
                if (midx as i64) >= n_mems { return SV_FALLBACK; }
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                vsp += 1;
                m.insns.push(wdec::Instruction { opcode: 0x3F, imm_kind: wdec::IMM_INDEX, a: midx, .. });
            },
            0x40 => {
                if pos >= end { return SV_FALLBACK; }
                let b0 = bytes[pos]; pos += 1;
                var midx: u32 = b0;
                if b0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, b0);
                    if !ok { return SV_FALLBACK; }
                    midx = v;
                }
                if midx != 0 && !features.multi_memory {
                    return SV_FALLBACK;
                }
                if (midx as i64) >= n_mems { return SV_FALLBACK; }
                let it: u8 = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, it, it, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: 0x40, imm_kind: wdec::IMM_INDEX, a: midx, .. });
            },
            0x43 => {
                if pos + 4 > end { return SV_FALLBACK; }
                let fv = binary::u32le(bytes, pos);
                pos += 4;
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = SV_F32;
                vsp += 1;
                m.insns.push(wdec::Instruction { opcode: 0x43, imm_kind: wdec::IMM_F32, a: fv, .. });
            },
            0x44 => {
                if pos + 8 > end { return SV_FALLBACK; }
                let fv = binary::u64le(bytes, pos);
                pos += 8;
                if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                    return SV_FALLBACK;
                }
                ctx.vstack[vsp] = SV_F64;
                vsp += 1;
                m.insns.push(wdec::Instruction { opcode: 0x44, imm_kind: wdec::IMM_F64, u64_val: fv, .. });
            },
            0x45, 0x67, 0x68, 0x69 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F,
            0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78 => {
                if vsp >= cur_h + 2 {
                    let b = ctx.vstack[vsp - 1];
                    let a = ctx.vstack[vsp - 2];
                    if (b != SV_I32 && b != 0) || (a != SV_I32 && a != 0) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp - 2] = SV_I32;
                    vsp -= 1;
                } else if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I32, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x50 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: 0x50, imm_kind: wdec::IMM_NONE, .. });
            },
            0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A => {
                if vsp >= cur_h + 2 {
                    let b = ctx.vstack[vsp - 1];
                    let a = ctx.vstack[vsp - 2];
                    if (b != SV_I64 && b != 0) || (a != SV_I64 && a != 0) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp - 2] = SV_I32;
                    vsp -= 1;
                } else if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F32, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x61, 0x62, 0x63, 0x64, 0x65, 0x66 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F64, SV_I32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x79, 0x7A, 0x7B => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A => {
                if vsp >= cur_h + 2 {
                    let b = ctx.vstack[vsp - 1];
                    let a = ctx.vstack[vsp - 2];
                    if (b != SV_I64 && b != 0) || (a != SV_I64 && a != 0) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp - 2] = SV_I64;
                    vsp -= 1;
                } else if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, SV_I64, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90, 0x91 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F32, SV_F32, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0x99, 0x9A, 0x9B, 0x9C, 0x9D, 0x9E, 0x9F => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F64, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6 => {
                if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F64, SV_F64, max_stack) {
                    return SV_FALLBACK;
                }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xA7 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: 0xA7, imm_kind: wdec::IMM_NONE, .. });
            },
            0xA8, 0xA9, 0xBC => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_I32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xAA, 0xAB => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_I32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xAC, 0xAD => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xAE, 0xAF => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_I64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xB0, 0xB1, 0xBD => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_I64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xB2, 0xB3, 0xBE => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_F32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xB4, 0xB5 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_F32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xB6 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F64, SV_F32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xB7, 0xB8 => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_F64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xB9, 0xBA, 0xBF => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_F64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xBB => {
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_F32, SV_F64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xC0, 0xC1 => {
                if !allow_signext { return SV_FALLBACK; }
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32, SV_I32, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xC2, 0xC3, 0xC4 => {
                if !allow_signext { return SV_FALLBACK; }
                if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64, SV_I64, max_stack) { return SV_FALLBACK; }
                m.insns.push(wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. });
            },
            0xFC => {
                if pos >= end { return SV_FALLBACK; }
                let sb0 = bytes[pos]; pos += 1;
                var sub: u32 = sb0;
                if sb0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, sb0);
                    if !ok { return SV_FALLBACK; }
                    sub = v;
                }
                if sub <= 7 {
                    if !allow_sat { return SV_FALLBACK; }
                    let src_t: u8 = if (sub & 2) == 0 { SV_F32 } else { SV_F64 };
                    let dst_t: u8 = if sub < 4 { SV_I32 } else { SV_I64 };
                    if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, src_t, dst_t, max_stack) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFC00 | (sub as u16), imm_kind: wdec::IMM_NONE, .. });
                } else if sub == 8 {
                    if !allow_bulk { return SV_FALLBACK; }
                    m.saw_data_count_op = true;
                    if pos >= end { return SV_FALLBACK; }
                    let d0 = bytes[pos]; pos += 1;
                    var didx: u32 = d0;
                    if d0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, d0); if !ok { return SV_FALLBACK; } didx = v; }
                    if pos >= end { return SV_FALLBACK; }
                    let m0 = bytes[pos]; pos += 1;
                    var midx: u32 = m0;
                    if m0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, m0); if !ok { return SV_FALLBACK; } midx = v; }
                    if midx != 0 && !features.multi_memory { return SV_FALLBACK; }
                    if (didx as i64) >= n_data || (midx as i64) >= n_mems { return SV_FALLBACK; }
                    let dst_t: u8 = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, dst_t) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFC08, imm_kind: wdec::IMM_PAIR, a: didx, b: midx, .. });
                } else if sub == 9 {
                    if !allow_bulk { return SV_FALLBACK; }
                    m.saw_data_count_op = true;
                    if pos >= end { return SV_FALLBACK; }
                    let d0 = bytes[pos]; pos += 1;
                    var didx: u32 = d0;
                    if d0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, d0); if !ok { return SV_FALLBACK; } didx = v; }
                    if (didx as i64) >= n_data { return SV_FALLBACK; }
                    m.insns.push(wdec::Instruction { opcode: 0xFC09, imm_kind: wdec::IMM_INDEX, a: didx, .. });
                } else if sub == 10 {
                    if !allow_bulk { return SV_FALLBACK; }
                    if pos >= end { return SV_FALLBACK; }
                    let d0 = bytes[pos]; pos += 1;
                    var dst_m: u32 = d0;
                    if d0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, d0); if !ok { return SV_FALLBACK; } dst_m = v; }
                    if pos >= end { return SV_FALLBACK; }
                    let s0 = bytes[pos]; pos += 1;
                    var src_m: u32 = s0;
                    if s0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, s0); if !ok { return SV_FALLBACK; } src_m = v; }
                    if (dst_m != 0 || src_m != 0) && !features.multi_memory { return SV_FALLBACK; }
                    if (dst_m as i64) >= n_mems || (src_m as i64) >= n_mems { return SV_FALLBACK; }
                    let dt: u8 = if ctx.mem_is64[dst_m] { SV_I64 } else { SV_I32 };
                    let st_m: u8 = if ctx.mem_is64[src_m] { SV_I64 } else { SV_I32 };
                    let nt: u8 = if ctx.mem_is64[dst_m] && ctx.mem_is64[src_m] { SV_I64 } else { SV_I32 };
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, nt) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, st_m) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, dt) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFC0A, imm_kind: wdec::IMM_PAIR, a: dst_m, b: src_m, .. });
                } else if sub == 11 {
                    if !allow_bulk { return SV_FALLBACK; }
                    if pos >= end { return SV_FALLBACK; }
                    let m0 = bytes[pos]; pos += 1;
                    var midx: u32 = m0;
                    if m0 >= 0x80 { let v, ok = sv_read_u32_slow(bytes, pos, end, m0); if !ok { return SV_FALLBACK; } midx = v; }
                    if midx != 0 && !features.multi_memory { return SV_FALLBACK; }
                    if (midx as i64) >= n_mems { return SV_FALLBACK; }
                    let it: u8 = if ctx.mem_is64[midx] { SV_I64 } else { SV_I32 };
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I32) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFC0B, imm_kind: wdec::IMM_INDEX, a: midx, .. });
                } else if sub >= 19 && sub <= 22 {
                    if !allow_wide { return SV_FALLBACK; }
                    if sub <= 20 {
                        if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) {
                            return SV_FALLBACK;
                        }
                    } else {
                        if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_I64) {
                            return SV_FALLBACK;
                        }
                    }
                    if vsp + 2 > ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 2, max_stack) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp] = SV_I64; ctx.vstack[vsp + 1] = SV_I64; vsp += 2;
                    m.insns.push(wdec::Instruction { opcode: 0xFC00 | (sub as u16), imm_kind: wdec::IMM_NONE, .. });
                } else {
                    return SV_FALLBACK;
                }
            },
            0xFD => {
                if !allow_simd { return SV_FALLBACK; }
                if pos >= end { return SV_FALLBACK; }
                let sb0 = bytes[pos]; pos += 1;
                var sub: u32 = sb0;
                if sb0 >= 0x80 {
                    let v, ok = sv_read_u32_slow(bytes, pos, end, sb0);
                    if !ok { return SV_FALLBACK; }
                    sub = v;
                }
                if sub <= 10 || sub == 92 || sub == 93 {
                    var nat: u32 = 4;
                    if sub >= 1 && sub <= 6 { nat = 3; }
                    else if sub == 7 { nat = 0; }
                    else if sub == 8 { nat = 1; }
                    else if sub == 9 || sub == 92 { nat = 2; }
                    else if sub == 10 || sub == 93 { nat = 3; }
                    var ma: u32 = 0; var mm: u32 = 0; var mo: u64 = 0;
                    let it, st = sv_read_memarg_full(bytes, pos, end, ctx, features, nat, ma, mm, mo);
                    if st != SV_OK { return st; }
                    if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, it, SV_V128, max_stack) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFD00 | (sub as u16), imm_kind: wdec::IMM_MEMARG, a: ma, b: mm, u64_val: mo, .. });
                } else if sub == 11 {
                    var ma: u32 = 0; var mm: u32 = 0; var mo: u64 = 0;
                    let it, st = sv_read_memarg_full(bytes, pos, end, ctx, features, 4, ma, mm, mo);
                    if st != SV_OK { return st; }
                    if !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128) || !sv_pop1(ctx.vstack, vsp, cur_h, cur_unreach, it) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFD0B, imm_kind: wdec::IMM_MEMARG, a: ma, b: mm, u64_val: mo, .. });
                } else if sub == 12 {
                    if pos + 16 > end { return SV_FALLBACK; }
                    let v0 = binary::u64le(bytes, pos);
                    let v1 = binary::u64le(bytes, pos + 8);
                    pos += 16;
                    if vsp >= ctx.vstack.len && !sv_grow_stack(ctx.vstack, vsp + 1, max_stack) {
                        return SV_FALLBACK;
                    }
                    ctx.vstack[vsp] = SV_V128; vsp += 1;
                    m.insns.push(wdec::Instruction { opcode: 0xFD0C, imm_kind: wdec::IMM_BYTES16, u64_val: v0, u64_val2: v1, .. });
                } else if sub == 13 {
                    if pos + 16 > end { return SV_FALLBACK; }
                    for k in 0..16 {
                        if bytes[pos + k] >= 32 { return SV_FALLBACK; }
                    }
                    let v0 = binary::u64le(bytes, pos);
                    let v1 = binary::u64le(bytes, pos + 8);
                    pos += 16;
                    if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128, SV_V128, SV_V128, max_stack) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFD0D, imm_kind: wdec::IMM_BYTES16, u64_val: v0, u64_val2: v1, .. });
                } else if sub >= 15 && sub <= 20 {
                    var st_t: u8 = SV_I32;
                    if sub == 18 { st_t = SV_I64; }
                    else if sub == 19 { st_t = SV_F32; }
                    else if sub == 20 { st_t = SV_F64; }
                    if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, st_t, SV_V128, max_stack) {
                        return SV_FALLBACK;
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFD00 | (sub as u16), imm_kind: wdec::IMM_NONE, .. });
                } else if sub >= 21 && sub <= 34 {
                    if pos >= end { return SV_FALLBACK; }
                    let lane = bytes[pos]; pos += 1;
                    var max_lane: u8 = 16;
                    var scalar_t: u8 = SV_I32;
                    var is_replace = false;
                    if sub <= 22 { max_lane = 16; scalar_t = SV_I32; }
                    else if sub == 23 { max_lane = 16; scalar_t = SV_I32; is_replace = true; }
                    else if sub <= 25 { max_lane = 8; scalar_t = SV_I32; }
                    else if sub == 26 { max_lane = 8; scalar_t = SV_I32; is_replace = true; }
                    else if sub <= 28 { max_lane = 4; scalar_t = SV_I32; }
                    else if sub == 29 { max_lane = 2; scalar_t = SV_I64; }
                    else if sub == 30 { max_lane = 2; scalar_t = SV_I64; is_replace = true; }
                    else if sub == 31 { max_lane = 4; scalar_t = SV_F32; }
                    else if sub == 32 { max_lane = 4; scalar_t = SV_F32; is_replace = true; }
                    else if sub == 33 { max_lane = 2; scalar_t = SV_F64; }
                    else { max_lane = 2; scalar_t = SV_F64; is_replace = true; }
                    if sub == 28 { is_replace = true; }
                    if lane >= max_lane { return SV_FALLBACK; }
                    if is_replace {
                        if !sv_pop2_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128, scalar_t, SV_V128, max_stack) {
                            return SV_FALLBACK;
                        }
                    } else {
                        if !sv_pop1_push1(ctx.vstack, vsp, cur_h, cur_unreach, SV_V128, scalar_t, max_stack) {
                            return SV_FALLBACK;
                        }
                    }
                    m.insns.push(wdec::Instruction { opcode: 0xFD00 | (sub as u16), imm_kind: wdec::IMM_INDEX, a: lane, .. });
                } else {
                    return SV_FALLBACK;
                }
            },
            _ => {
                return SV_FALLBACK;
            },
        }
        if vsp > ctx.stack_peak { ctx.stack_peak = vsp; }
    }
    return SV_FALLBACK;
}

// A zero result delegates to the ordinary decoder. Otherwise the high
// word is the local count, the low word counts instructions (including
// end), and the top bit records a data-count instruction. These fields
// fit the default limits. Fold them in body order on the caller.
fn sv_body_result(bytes: const u8[:], m: wdec::Module&, features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&, bi: i64, ctx: FastValCtx&) -> u64 {
    var locals: i64 = 0;
    var insns: i64 = 0;
    let prev = m.saw_data_count_op;
    m.saw_data_count_op = false;
    let status = sv_validate_body(bytes,m,features,limits,bi,ctx,locals,insns);
    let used_data = m.saw_data_count_op;
    m.saw_data_count_op = prev;
    if status != SV_OK { return 0; }
    var result = ((locals as u64) << 32) | (insns as u64);
    if used_data { result |= (1 as u64)<<63; }
    return result;
}

// Deterministic largest-first order for parallel streaming validation so
// giant function bodies start at t=0 instead of straggling at the tail.
fn sv_body_order(m: const wdec::Module&, order: i64[>..]&) {
    order.clear();
    var big: i64[>..] = [];
    var small: i64[>..] = [];
    for bi in m.bodies.len {
        let sz = m.bodies[bi].body_span.end - m.bodies[bi].body_span.start;
        if sz >= 4096 { big.push(bi); }
        else { small.push(bi); }
    }
    for i in 1..big.len {
        let key = big[i];
        let ksz = m.bodies[key].body_span.end - m.bodies[key].body_span.start;
        var j = i - 1;
        while j >= 0 && (m.bodies[big[j]].body_span.end - m.bodies[big[j]].body_span.start) < ksz {
            big[j + 1] = big[j];
            j -= 1;
        }
        big[j + 1] = key;
    }
    for bi in big { order.push(bi); }
    for bi in small { order.push(bi); }
}

// Each worker decodes the same immutable section directory. The caller
// already validated all sections before publishing the borrowed bytes.
fn validation_worker(work: wtype::OrderedWork, bytes: const u8[:], tag: i64) -> bool {
    let profile = tag & 3;
    var features = wtype::features_stable_core();
    if profile == 1 { features = wtype::features_mvp(); }
    else if profile == 2 { features = wtype::features_all_phase3_core(); }
    else if profile != 0 { return false; }
    var limits = wtype::limits_default();
    if (tag&4) != 0 { limits.max_type_work = tag >> 3; }
    var m = wdec::Module {};
    let e = wdec::decode_module_opt(bytes,features,limits,m,true);
    if !wtype::err_is_ok(e) || m.bodies.len != work.count { return false; }
    if (tag&4) != 0 { return validate_decoded_worker(work,bytes,features,limits,m); }
    var ctx = FastValCtx {};
    sv_init_tables(m,ctx);
    ctx.vstack.resize(2048,0);
    var order: i64[>..] = [];
    sv_body_order(m, order);
    return wtype::map_lane(work) { slot => sv_body_result(bytes,m,features,limits,order[slot],ctx) };
}

fn sv_parallel(bytes: const u8[:], m: wdec::Module&, features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&, ctx: FastValCtx&, results: u64[>..]&) -> bool {
    let threads0,profile = body_plan(m,bytes.len,features,limits);
    if threads0 < 2 { return false; }
    var threads = threads0;
    if limits.compile_threads == 0 {
        // Scale workers smoothly with module size to avoid copying/decoding the
        // section directory on more threads than the body work justifies.
        var target = bytes.len / 524288;
        if target < 2 { target = 2; }
        if target < threads { threads = target; }
    }
    var order: i64[>..] = [];
    sv_body_order(m, order);
    var slot_results: u64[>..] = [];
    let ok = wtype::map_ordered(bytes,profile,m.bodies.len,threads,slot_results) { slot =>
        sv_body_result(bytes,m,features,limits,order[slot],ctx)
    };
    if !ok { return false; }
    results.resize(m.bodies.len, 0);
    for slot in order.len {
        results[order[slot]] = slot_results[slot];
    }
    return true;
}

// Metadata-only validation. Export names are spans into bytes. This path
// deliberately leaves the module without an owned byte copy or executable
// instruction stream. Use decode_module for instantiation or branch hints.
fn validate_module_streaming(
    bytes: const u8[:],
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    m: wdec::Module&,
) -> wtype::Error {
    // Custom validation budgets require the module-wide prepass and
    // ordered subtype accounting of the full validator.
    let defaults = wtype::limits_default();
    if limits.max_type_work != defaults.max_type_work || limits.max_total_locals != defaults.max_total_locals
        || limits.max_locals != defaults.max_locals || limits.max_instructions != defaults.max_instructions
        || limits.max_stack_height != defaults.max_stack_height {
        let full = wdec::decode_module(bytes, features, limits, m);
        if !wtype::err_is_ok(full) { return full; }
        return validate_decoded_input(m, features, limits);
    }
    let result = validate_streamed(bytes, features, limits, m);
    if wtype::err_is_ok(result) { return result; }
    // A framing error in a later section can hide a malformed earlier
    // body. Replay the full decode in binary order for the diagnostic.
    var retry = wdec::Module {};
    let decoded = wdec::decode_module(bytes, features, limits, retry);
    if !wtype::err_is_ok(decoded) { return decoded; }
    return validate_module(retry, features, limits);
}

fn validate_streamed(bytes: const u8[:], features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&, m: wdec::Module&) -> wtype::Error {
    let ed = wdec::decode_module_opt(bytes, features, limits, m, true);
    if !wtype::err_is_ok(ed) { return ed; }

    var st = ValState {};
    let es = validate_module_sections(m, features, bytes, st, limits);
    if !wtype::err_is_ok(es) { return es; }

    var ctx = FastValCtx {};
    sv_init_tables(m, ctx);
    ctx.vstack.resize(if limits.max_stack_height < 2048 { limits.max_stack_height } else { 2048 }, 0);

    var results: u64[>..] = [];
    let parallel = sv_parallel(bytes,m,features,limits,ctx,results);
    var total_locals: i64 = 0;
    var total_insns = m.budget.instructions;
    var params: i64 = 0;
    for bi in m.bodies.len {
        let n = m.subtypes[m.functions[bi]].len1;
        params += n;
        let before = total_locals;
        var res = SV_FALLBACK;
        if !parallel {
            res = sv_validate_body(bytes,m,features,limits,bi,ctx,total_locals,total_insns);
        } else if results[bi] != 0 {
            let item = results[bi];
            total_locals += ((item >> 32) & 0x7fffffff) as i64;
            total_insns += (item & 0xffffffff) as i64;
            if total_insns > limits.max_instructions {
                return wtype::err_new(wtype::ErrorKind.ResourceLimit,"instruction limit exceeded");
            }
            if (item >> 63) != 0 { m.saw_data_count_op = true; }
            res = SV_OK;
        }
        // Preserve the full decoder's diagnostic and error category on
        // failure, including when a later instruction is malformed.
        if res != SV_OK {
            let eb_dec = wdec::decode_single_body_into(bytes, features, limits, m, bi, total_locals);
            if !wtype::err_is_ok(eb_dec) { return eb_dec; }
            let budget = wdec::budget_error(m.budget);
            if !wtype::err_is_ok(budget) { return budget; }
            total_insns += m.bodies[bi].insns_len;
            if total_insns > limits.max_instructions {
                return wtype::err_new(wtype::ErrorKind.ResourceLimit, "instruction limit exceeded");
            }
            let eb_val = validate_function_body(m, features, limits, bi, st);
            if !wtype::err_is_ok(eb_val) { return eb_val; }
        }
        if n + total_locals - before > limits.max_locals || params + total_locals > limits.max_total_locals {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit, "module local limit");
        }
    }

    if m.saw_data_count_op && !m.has_data_count {
        return wtype::err_new(wtype::ErrorKind.Decode, "data count section required");
    }
    return wtype::err_ok();
}
