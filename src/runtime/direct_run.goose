namespace wrt;

import std;
import types.error;
import types.features;
import types.types;

// Lightweight zero-heap-region execution fast path for small, import-free,
// single-shot Wasm modules (both memory32/table32 and memory64/table64).
// Uses only fixed stack arrays so CLI startup avoids allocating full Engine/
// Store/Module region tables. Strictly validates every section and instruction;
// returns false on any error, trap, or unsupported construct so the caller
// falls back to the full Engine + Store for canonical diagnostics.

const DR_I32: u8 = 1;
const DR_I64: u8 = 2;

fn dr_uleb32(b: const u8[:], pos: i64&, end: i64) -> u32, bool {
    if pos >= end { return 0, false; }
    let b0 = b[pos]; pos += 1;
    if b0 < 0x80 { return b0 as u32, true; }
    var res: u32 = (b0 & 0x7F) as u32;
    var sh: u32 = 7;
    while pos < end {
        let x = b[pos]; pos += 1;
        let lo = (x & 0x7F) as u32;
        if sh == 28 && ((x & 0x80) != 0 || lo > 0x0F) { return 0, false; }
        res |= lo << sh;
        if (x & 0x80) == 0 { return res, true; }
        sh += 7;
    }
    return 0, false;
}

fn dr_uleb64(b: const u8[:], pos: i64&, end: i64) -> u64, bool {
    if pos >= end { return 0, false; }
    let b0 = b[pos]; pos += 1;
    if b0 < 0x80 { return b0 as u64, true; }
    var res: u64 = (b0 & 0x7F) as u64;
    var sh: u32 = 7;
    while pos < end {
        let x = b[pos]; pos += 1;
        let lo = (x & 0x7F) as u64;
        if sh == 63 && ((x & 0x80) != 0 || lo > 1) { return 0, false; }
        res |= lo << sh;
        if (x & 0x80) == 0 { return res, true; }
        sh += 7;
    }
    return 0, false;
}

fn dr_uleb_idx(b: const u8[:], pos: i64&, end: i64, is64: bool) -> u64, bool {
    if is64 { return dr_uleb64(b, pos, end); }
    let v, ok = dr_uleb32(b, pos, end);
    return v as u64, ok;
}

fn dr_sleb(b: const u8[:], pos: i64&, end: i64, bits: u32) -> i64, bool {
    var res: u64 = 0;
    var sh: u32 = 0;
    while pos < end {
        let x = b[pos]; pos += 1;
        let lo = (x & 0x7F) as u64;
        if sh + 7 >= bits {
            if (x & 0x80) != 0 { return 0, false; }
            let keep = bits - sh;
            let sign_bit = (x >> (keep - 1)) & 1;
            let hi = x >> keep;
            if sign_bit == 0 {
                if hi != 0 { return 0, false; }
            } else {
                let want = ((1 as u32) << (7 - keep)) - 1;
                if (hi as u32) != want { return 0, false; }
            }
        }
        if sh < 64 { res |= lo << sh; }
        sh += 7;
        if (x & 0x80) == 0 {
            if sh < 64 && (x & 0x40) != 0 {
                res |= (~(0 as u64)) << sh;
            }
            return res as! i64, true;
        }
    }
    return 0, false;
}

fn dr_val_tag(b: u8) -> u8 {
    if b == 0x7F { return DR_I32; }
    if b == 0x7E { return DR_I64; }
    return 0;
}

fn dr_utf8_valid(s: const u8[:]) -> bool {
    var i: i64 = 0;
    while i < s.len {
        let b = s[i];
        if b < 0x80 { i += 1; }
        else { return false; } // non-ASCII delegates to full decoder
    }
    return true;
}

// Sparse 4-block (256 B each) zero-initialized byte memory for small runs.
fn dr_mem_find(tags: u64[4]&, used: i64&, blk: u64) -> i64 {
    for i in 0..used {
        if tags[i] == blk { return i; }
    }
    if used >= 4 { return -1; }
    let idx = used;
    tags[idx] = blk;
    used += 1;
    return idx;
}

fn dr_mem_read_u8(tags: const u64[4]&, data: const u8[1024]&, used: i64, ea: u64) -> u8, bool {
    let blk = ea >> 8;
    for i in 0..used {
        if tags[i] == blk { return data[i * 256 + ((ea & 255) as i64)], true; }
    }
    return 0, true; // unwritten memory is zero
}

fn dr_mem_write_u8(tags: u64[4]&, data: u8[1024]&, used: i64&, ea: u64, v: u8) -> bool {
    let slot = dr_mem_find(tags, used, ea >> 8);
    if slot < 0 { return false; }
    data[slot * 256 + ((ea & 255) as i64)] = v;
    return true;
}

fn dr_try_run(
    raw: const u8[:],
    features: const wtype::FeatureSet&,
    limits: const wtype::ResourceLimits&,
    export_name: const u8[:],
    args: const wtype::Value[:],
    has_result: bool&,
    result_val: wtype::Value&,
) -> bool {
    if raw.len < 8 || raw.len > 4096 || limits.has_fuel || args.len > 8 || limits.max_call_depth < 1 { return false; }
    let ef = wtype::features_validate(features);
    if !wtype::err_is_ok(ef) { return false; }
    if raw[0] != 0x00 || raw[1] != 0x61 || raw[2] != 0x73 || raw[3] != 0x6D
        || raw[4] != 0x01 || raw[5] != 0x00 || raw[6] != 0x00 || raw[7] != 0x00 { return false; }

    // Fixed stack tables (max 16 types, 16 funcs, 4 tables, 1 memory, 16 exports).
    var ty_plen: u8[16] = [0; 16];
    var ty_rlen: u8[16] = [0; 16];
    var ty_ptags: u8[128] = [0; 128]; // 16 * 8
    var ty_rtag: u8[16] = [0; 16];
    var n_types: i64 = 0;
    var total_type_vals: i64 = 0;

    var fn_ty: u8[16] = [0; 16];
    var n_funcs: i64 = 0;

    var tbl_min: u64[4] = [0; 4];
    var tbl_is64: bool[4] = [false; 4];
    var n_tables: i64 = 0;
    var total_tbl_elems: u64 = 0;

    var has_mem = false;
    var mem_is64 = false;
    var mem_pages: u64 = 0;
    var mem_bytes: u64 = 0;

    var exp_start: i32[16] = [0; 16];
    var exp_end: i32[16] = [0; 16];
    var exp_kind: u8[16] = [0; 16];
    var exp_idx: u32[16] = [0; 16];
    var n_exports: i64 = 0;
    var target_fn: i64 = -1;

    var body_start: i32[16] = [0; 16];
    var body_end: i32[16] = [0; 16];
    var n_bodies: i64 = 0;

    var pos: i64 = 8;
    var last_rank: u32 = 0;
    var seen_mask: u32 = 0;

    while pos < raw.len {
        let sid = raw[pos]; pos += 1;
        let slen_u, ok_len = dr_uleb32(raw, pos, raw.len);
        if !ok_len { return false; }
        let send = pos + (slen_u as i64);
        if send > raw.len { return false; }

        if sid == 0 {
            // Skip custom section only if name is valid ASCII UTF-8.
            let nlen, ok_nl = dr_uleb32(raw, pos, send);
            if !ok_nl || pos + (nlen as i64) > send { return false; }
            if !dr_utf8_valid(raw[pos..pos + (nlen as i64)]) { return false; }
            pos = send;
            continue;
        }
        var rank: u32 = 0;
        if sid >= 1 && sid <= 5 { rank = sid; }
        else if sid == 13 { rank = 6; }
        else if sid >= 6 && sid <= 9 { rank = sid + 1; }
        else if sid == 12 { rank = 11; }
        else if sid == 10 { rank = 12; }
        else if sid == 11 { rank = 13; }
        else { return false; }
        let bit: u32 = (1 as u32) << sid;
        if rank < last_rank || (seen_mask & bit) != 0 { return false; }
        last_rank = rank;
        seen_mask |= bit;

        if sid == 1 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || (cnt as i64) > 16 || (cnt as i64) > limits.max_types { return false; }
            for ti in 0..(cnt as i64) {
                if pos >= send || raw[pos] != 0x60 { return false; }
                pos += 1;
                let np, okp = dr_uleb32(raw, pos, send);
                if !okp || np > 8 { return false; }
                for k in 0..(np as i64) {
                    if pos >= send { return false; }
                    let tg = dr_val_tag(raw[pos]); pos += 1;
                    if tg == 0 { return false; }
                    ty_ptags[ti * 8 + k] = tg;
                }
                let nr, okr = dr_uleb32(raw, pos, send);
                if !okr || nr > 1 { return false; }
                var rt: u8 = 0;
                if nr == 1 {
                    if pos >= send { return false; }
                    rt = dr_val_tag(raw[pos]); pos += 1;
                    if rt == 0 { return false; }
                }
                if 2 + (np as i64) + (nr as i64) > limits.max_type_work { return false; }
                total_type_vals += (np as i64) + (nr as i64);
                ty_plen[ti] = np as! u8;
                ty_rlen[ti] = nr as! u8;
                ty_rtag[ti] = rt;
            }
            n_types = cnt as i64;
        } else if sid == 2 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || cnt != 0 { return false; }
        } else if sid == 3 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || (cnt as i64) > 16 || (cnt as i64) > limits.max_functions { return false; }
            for fi in 0..(cnt as i64) {
                let tidx, ok_t = dr_uleb32(raw, pos, send);
                if !ok_t || (tidx as i64) >= n_types { return false; }
                fn_ty[fi] = tidx as! u8;
            }
            n_funcs = cnt as i64;
        } else if sid == 4 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || (cnt as i64) > 4 || (cnt as i64) > limits.max_tables { return false; }
            if cnt > 1 && !features.reference_types { return false; }
            for ti in 0..(cnt as i64) {
                if pos >= send { return false; }
                let et = raw[pos]; pos += 1;
                if et != 0x70 && et != 0x6F { return false; }
                if et == 0x6F && !features.reference_types { return false; }
                if pos >= send { return false; }
                let flags = raw[pos]; pos += 1;
                if (flags & ~5) != 0 { return false; }
                let is64 = (flags & 4) != 0;
                let has_max = (flags & 1) != 0;
                if is64 && !features.memory64 { return false; }
                let min_v, okm = dr_uleb_idx(raw, pos, send, is64);
                if !okm { return false; }
                let max_addr: u64 = if is64 { 0xFFFFFFFFFFFFFFFF } else { 0xFFFFFFFF };
                if min_v > max_addr { return false; }
                if has_max {
                    let max_v, okx = dr_uleb_idx(raw, pos, send, is64);
                    if !okx || max_v < min_v || max_v > max_addr { return false; }
                }
                if min_v > (limits.max_table_elements as u64) { return false; }
                if min_v > (limits.max_store_table_elements as u64) - total_tbl_elems { return false; }
                total_tbl_elems += min_v;
                tbl_min[ti] = min_v;
                tbl_is64[ti] = is64;
            }
            n_tables = cnt as i64;
        } else if sid == 5 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || cnt > 1 || (cnt as i64) > limits.max_memories { return false; }
            if cnt == 1 {
                if pos >= send { return false; }
                let flags = raw[pos]; pos += 1;
                if (flags & ~5) != 0 { return false; } // reject shared/custom-page-size to fallback
                let is64 = (flags & 4) != 0;
                let has_max = (flags & 1) != 0;
                if is64 && !features.memory64 { return false; }
                let min_v, okm = dr_uleb_idx(raw, pos, send, is64);
                if !okm { return false; }
                let max_addr: u64 = if is64 { (1 as u64) << 48 } else { 65536 };
                if min_v > max_addr { return false; }
                if has_max {
                    let max_v, okx = dr_uleb_idx(raw, pos, send, is64);
                    if !okx || max_v < min_v || max_v > max_addr { return false; }
                }
                if min_v > (limits.max_memory_pages as u64)
                    || min_v > (limits.max_memory_bytes >> 16)
                    || min_v > (limits.max_store_memory_bytes >> 16) { return false; }
                let blen = min_v << 16;
                if blen > limits.max_memory_bytes || blen > limits.max_store_memory_bytes { return false; }
                has_mem = true;
                mem_is64 = is64;
                mem_pages = min_v;
                mem_bytes = blen;
            }
        } else if sid == 7 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || (cnt as i64) > 16 { return false; }
            for ei in 0..(cnt as i64) {
                let nlen, ok_nl = dr_uleb32(raw, pos, send);
                if !ok_nl || pos + (nlen as i64) > send { return false; }
                let ns = pos;
                let ne = pos + (nlen as i64);
                pos = ne;
                if !dr_utf8_valid(raw[ns..ne]) { return false; }
                for prev in 0..ei {
                    if raw[ns..ne] == raw[exp_start[prev]..exp_end[prev]] { return false; }
                }
                if pos >= send { return false; }
                let ek = raw[pos]; pos += 1;
                let eidx, ok_i = dr_uleb32(raw, pos, send);
                if !ok_i { return false; }
                if ek == 0 { if (eidx as i64) >= n_funcs { return false; } }
                else if ek == 1 { if (eidx as i64) >= n_tables { return false; } }
                else if ek == 2 { if !has_mem || eidx != 0 { return false; } }
                else { return false; }
                exp_start[ei] = ns as! i32;
                exp_end[ei] = ne as! i32;
                exp_kind[ei] = ek;
                exp_idx[ei] = eidx;
                if ek == 0 && raw[ns..ne] == export_name { target_fn = eidx as i64; }
            }
            n_exports = cnt as i64;
        } else if sid == 10 {
            let cnt, ok = dr_uleb32(raw, pos, send);
            if !ok || (cnt as i64) != n_funcs { return false; }
            for bi in 0..(cnt as i64) {
                let bsz, ok_b = dr_uleb32(raw, pos, send);
                if !ok_b || pos + (bsz as i64) > send { return false; }
                body_start[bi] = pos as! i32;
                body_end[bi] = (pos + (bsz as i64)) as! i32;
                pos += bsz as i64;
            }
            n_bodies = cnt as i64;
        } else {
            return false;
        }
        if pos != send { return false; }
    }

    if n_bodies != n_funcs || target_fn < 0 { return false; }
    if n_types > limits.max_canonical_types { return false; }
    if n_types * 120 + total_type_vals * 12 > limits.max_canonical_type_bytes { return false; }
    if n_funcs + n_tables + (if has_mem { 1 } else { 0 }) > limits.max_store_objects { return false; }

    // Validate ALL function bodies strictly (straight-line scalar/memory/table subset).
    var total_insns: i64 = 0;
    var total_locals: i64 = 0;
    let mem_tag: u8 = if !has_mem { 0 } else if mem_is64 { DR_I64 } else { DR_I32 };
    var target_code_start: i64 = 0;
    var target_code_end: i64 = 0;

    for bi in 0..n_bodies {
        var p: i64 = body_start[bi];
        let e: i64 = body_end[bi];
        let ti = fn_ty[bi] as i64;
        let np = ty_plen[ti] as i64;
        let nr = ty_rlen[ti] as i64;
        let rt = ty_rtag[ti];

        var ltags: u8[32] = [0; 32];
        for k in 0..np { ltags[k] = ty_ptags[ti * 8 + k]; }
        var nl = np;

        let ndecls, okd = dr_uleb32(raw, p, e);
        if !okd { return false; }
        for _ in 0..(ndecls as i64) {
            let lcnt, okc = dr_uleb32(raw, p, e);
            if !okc || p >= e { return false; }
            let lt = dr_val_tag(raw[p]); p += 1;
            if lt == 0 || nl + (lcnt as i64) > 32 { return false; }
            for _ in 0..(lcnt as i64) { ltags[nl] = lt; nl += 1; }
        }
        total_locals += nl;
        if nl > limits.max_locals || total_locals > limits.max_total_locals { return false; }
        if bi == target_fn {
            target_code_start = p;
            target_code_end = e;
        }

        var vtypes: u8[64] = [0; 64];
        var vsp: i64 = 0;
        var finished = false;
        while p < e {
            let op = raw[p]; p += 1;
            total_insns += 1;
            if total_insns > limits.max_instructions { return false; }
            if op == 0x0B {
                if p != e { return false; }
                if nr == 0 {
                    if vsp != 0 { return false; }
                } else {
                    if vsp != 1 || vtypes[0] != rt { return false; }
                }
                finished = true;
                break;
            } else if op == 0x01 {
                // nop
            } else if op == 0x1A {
                if vsp < 1 { return false; }
                vsp -= 1;
            } else if op == 0x20 {
                let idx, ok = dr_uleb32(raw, p, e);
                if !ok || (idx as i64) >= nl || vsp >= 64 || vsp >= limits.max_stack_height { return false; }
                vtypes[vsp] = ltags[idx]; vsp += 1;
            } else if op == 0x21 || op == 0x22 {
                let idx, ok = dr_uleb32(raw, p, e);
                if !ok || (idx as i64) >= nl || vsp < 1 || vtypes[vsp - 1] != ltags[idx] { return false; }
                if op == 0x21 { vsp -= 1; }
            } else if op == 0x41 || op == 0x42 {
                let _, ok = dr_sleb(raw, p, e, if op == 0x41 { 32 } else { 64 });
                if !ok || vsp >= 64 || vsp >= limits.max_stack_height { return false; }
                vtypes[vsp] = if op == 0x41 { DR_I32 } else { DR_I64 }; vsp += 1;
            } else if op == 0x28 || op == 0x29 || op == 0x2C || op == 0x2D || op == 0x2E || op == 0x2F
                   || op == 0x30 || op == 0x31 || op == 0x32 || op == 0x33 || op == 0x34 || op == 0x35 {
                if !has_mem || vsp < 1 || vtypes[vsp - 1] != mem_tag { return false; }
                let align, oka = dr_uleb32(raw, p, e);
                if !oka || align >= 64 { return false; }
                let nat: u32 = if op == 0x28 || op == 0x34 || op == 0x35 { 2 }
                    else if op == 0x29 { 3 }
                    else if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 { 1 } else { 0 };
                if align > nat { return false; }
                let _, oko = dr_uleb_idx(raw, p, e, mem_is64);
                if !oko { return false; }
                vtypes[vsp - 1] = if op == 0x29 || op >= 0x30 { DR_I64 } else { DR_I32 };
            } else if op == 0x36 || op == 0x37 || op == 0x3A || op == 0x3B || op == 0x3C || op == 0x3D || op == 0x3E {
                let vt: u8 = if op == 0x37 || op >= 0x3C { DR_I64 } else { DR_I32 };
                if !has_mem || vsp < 2 || vtypes[vsp - 1] != vt || vtypes[vsp - 2] != mem_tag { return false; }
                let align, oka = dr_uleb32(raw, p, e);
                if !oka || align >= 64 { return false; }
                let nat: u32 = if op == 0x36 || op == 0x3E { 2 }
                    else if op == 0x37 { 3 }
                    else if op == 0x3B || op == 0x3D { 1 } else { 0 };
                if align > nat { return false; }
                let _, oko = dr_uleb_idx(raw, p, e, mem_is64);
                if !oko { return false; }
                vsp -= 2;
            } else if op == 0x3F {
                if !has_mem || p >= e || raw[p] != 0 || vsp >= 64 || vsp >= limits.max_stack_height { return false; }
                p += 1;
                vtypes[vsp] = mem_tag; vsp += 1;
            } else if op == 0x6A || op == 0x6B || op == 0x6C || op == 0x71 || op == 0x72 || op == 0x73 {
                if vsp < 2 || vtypes[vsp - 1] != DR_I32 || vtypes[vsp - 2] != DR_I32 { return false; }
                vsp -= 1;
            } else if op == 0x7C || op == 0x7D || op == 0x7E || op == 0x83 || op == 0x84 || op == 0x85 {
                if vsp < 2 || vtypes[vsp - 1] != DR_I64 || vtypes[vsp - 2] != DR_I64 { return false; }
                vsp -= 1;
            } else if op == 0xA7 {
                if vsp < 1 || vtypes[vsp - 1] != DR_I64 { return false; }
                vtypes[vsp - 1] = DR_I32;
            } else if op == 0xAC || op == 0xAD {
                if vsp < 1 || vtypes[vsp - 1] != DR_I32 { return false; }
                vtypes[vsp - 1] = DR_I64;
            } else if op == 0xFC {
                let sub, oks = dr_uleb32(raw, p, e);
                if !oks { return false; }
                if sub == 16 {
                    if !features.reference_types { return false; }
                    let tidx, okt = dr_uleb32(raw, p, e);
                    if !okt || (tidx as i64) >= n_tables || vsp >= 64 || vsp >= limits.max_stack_height { return false; }
                    vtypes[vsp] = if tbl_is64[tidx] { DR_I64 } else { DR_I32 }; vsp += 1;
                } else { return false; }
            } else {
                return false;
            }
        }
        if !finished { return false; }
    }

    // Check caller argument count and types against target function signature.
    let t_ty = fn_ty[target_fn] as i64;
    let t_np = ty_plen[t_ty] as i64;
    let t_nr = ty_rlen[t_ty] as i64;
    if args.len != t_np { return false; }
    var locs: u64[32] = [0; 32];
    for k in 0..t_np {
        let expect = ty_ptags[t_ty * 8 + k];
        if expect == DR_I32 {
            if args[k].kind != wtype::ValKind.I32 { return false; }
            locs[k] = args[k].lo & 0xFFFFFFFF;
        } else {
            if args[k].kind != wtype::ValKind.I64 { return false; }
            locs[k] = args[k].lo;
        }
    }

    // Execute validated target body directly on fixed stack buffers.
    var stack: u64[64] = [0; 64];
    var sp: i64 = 0;
    var mtags: u64[4] = [0; 4];
    var mdata: u8[1024] = [0; 1024];
    var mused: i64 = 0;
    var pc = target_code_start;
    let cend = target_code_end;

    while pc < cend {
        let op = raw[pc]; pc += 1;
        if op == 0x0B {
            break;
        } else if op == 0x01 {
            // nop
        } else if op == 0x1A {
            sp -= 1;
        } else if op == 0x20 {
            let idx, _ = dr_uleb32(raw, pc, cend);
            stack[sp] = locs[idx]; sp += 1;
        } else if op == 0x21 {
            let idx, _ = dr_uleb32(raw, pc, cend);
            sp -= 1; locs[idx] = stack[sp];
        } else if op == 0x22 {
            let idx, _ = dr_uleb32(raw, pc, cend);
            locs[idx] = stack[sp - 1];
        } else if op == 0x41 {
            let v, _ = dr_sleb(raw, pc, cend, 32);
            stack[sp] = (v as! u32) as u64; sp += 1;
        } else if op == 0x42 {
            let v, _ = dr_sleb(raw, pc, cend, 64);
            stack[sp] = v as! u64; sp += 1;
        } else if op == 0x28 || op == 0x29 || op == 0x2C || op == 0x2D || op == 0x2E || op == 0x2F
               || op == 0x30 || op == 0x31 || op == 0x32 || op == 0x33 || op == 0x34 || op == 0x35 {
            let _, _ = dr_uleb32(raw, pc, cend);
            let off, _ = dr_uleb_idx(raw, pc, cend, mem_is64);
            let base = if mem_is64 { stack[sp - 1] } else { stack[sp - 1] & 0xFFFFFFFF };
            let ea = base + off;
            if ea < base { return false; }
            let w: u64 = if op == 0x29 { 8 } else if op == 0x28 || op == 0x34 || op == 0x35 { 4 }
                else if op == 0x2E || op == 0x2F || op == 0x32 || op == 0x33 { 2 } else { 1 };
            if ea > mem_bytes || w > mem_bytes - ea { return false; }
            var acc: u64 = 0;
            for bi in 0..(w as i64) {
                let bv, _ = dr_mem_read_u8(mtags, mdata, mused, ea + (bi as u64));
                acc |= (bv as u64) << ((bi * 8) as u32);
            }
            if op == 0x2C { acc = (((acc as! i8) as i32) as! u32) as u64; }
            else if op == 0x2E { acc = (((acc as! i16) as i32) as! u32) as u64; }
            else if op == 0x30 { acc = ((acc as! i8) as i64) as! u64; }
            else if op == 0x32 { acc = ((acc as! i16) as i64) as! u64; }
            else if op == 0x34 { acc = ((acc as! i32) as i64) as! u64; }
            stack[sp - 1] = acc;
        } else if op == 0x36 || op == 0x37 || op == 0x3A || op == 0x3B || op == 0x3C || op == 0x3D || op == 0x3E {
            let _, _ = dr_uleb32(raw, pc, cend);
            let off, _ = dr_uleb_idx(raw, pc, cend, mem_is64);
            sp -= 2;
            let base = if mem_is64 { stack[sp] } else { stack[sp] & 0xFFFFFFFF };
            let val = stack[sp + 1];
            let ea = base + off;
            if ea < base { return false; }
            let w: u64 = if op == 0x37 { 8 } else if op == 0x36 || op == 0x3E { 4 }
                else if op == 0x3B || op == 0x3D { 2 } else { 1 };
            if ea > mem_bytes || w > mem_bytes - ea { return false; }
            for bi in 0..(w as i64) {
                if !dr_mem_write_u8(mtags, mdata, mused, ea + (bi as u64), ((val >> ((bi * 8) as u32)) & 0xFF) as! u8) {
                    return false;
                }
            }
        } else if op == 0x3F {
            pc += 1;
            stack[sp] = mem_pages; sp += 1;
        } else if op == 0x6A { sp -= 1; stack[sp - 1] = (((stack[sp - 1] as! u32) + (stack[sp] as! u32)) as u64); }
        else if op == 0x6B { sp -= 1; stack[sp - 1] = (((stack[sp - 1] as! u32) - (stack[sp] as! u32)) as u64); }
        else if op == 0x6C { sp -= 1; stack[sp - 1] = (((stack[sp - 1] as! u32) * (stack[sp] as! u32)) as u64); }
        else if op == 0x71 { sp -= 1; stack[sp - 1] = (((stack[sp - 1] as! u32) & (stack[sp] as! u32)) as u64); }
        else if op == 0x72 { sp -= 1; stack[sp - 1] = (((stack[sp - 1] as! u32) | (stack[sp] as! u32)) as u64); }
        else if op == 0x73 { sp -= 1; stack[sp - 1] = (((stack[sp - 1] as! u32) ^ (stack[sp] as! u32)) as u64); }
        else if op == 0x7C { sp -= 1; stack[sp - 1] = stack[sp - 1] + stack[sp]; }
        else if op == 0x7D { sp -= 1; stack[sp - 1] = stack[sp - 1] - stack[sp]; }
        else if op == 0x7E { sp -= 1; stack[sp - 1] = stack[sp - 1] * stack[sp]; }
        else if op == 0x83 { sp -= 1; stack[sp - 1] = stack[sp - 1] & stack[sp]; }
        else if op == 0x84 { sp -= 1; stack[sp - 1] = stack[sp - 1] | stack[sp]; }
        else if op == 0x85 { sp -= 1; stack[sp - 1] = stack[sp - 1] ^ stack[sp]; }
        else if op == 0xA7 { stack[sp - 1] = stack[sp - 1] & 0xFFFFFFFF; }
        else if op == 0xAC { stack[sp - 1] = ((stack[sp - 1] as! i32) as i64) as! u64; }
        else if op == 0xAD { stack[sp - 1] = stack[sp - 1] & 0xFFFFFFFF; }
        else if op == 0xFC {
            let sub, _ = dr_uleb32(raw, pc, cend);
            if sub == 16 {
                let tidx, _ = dr_uleb32(raw, pc, cend);
                stack[sp] = tbl_min[tidx]; sp += 1;
            } else { return false; }
        } else {
            return false;
        }
    }

    if t_nr == 0 {
        has_result = false;
        return true;
    }
    has_result = true;
    if ty_rtag[t_ty] == DR_I32 {
        result_val = wtype::val_u32(stack[0] as! u32);
    } else {
        result_val = wtype::val_u64(stack[0]);
    }
    return true;
}
