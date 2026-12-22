namespace waot;

import std;
import binary;
import types.types;
import decode.module;

fn dce_mark_func(m: const wdec::Module&, fidx: u32, live: u8[>..]&, work: i64[>..]&) {
    if fidx < m.imported_funcs { return; }
    let bi = (fidx - m.imported_funcs) as i64;
    if bi >= m.bodies.len || live[bi] != 0 { return; }
    live[bi] = 1;
    work.push(bi);
}

fn dce_scan_expr_imp(m: const wdec::Module&, sp: wdec::ExprSpan, live: u8[>..]&, work: i64[>..]&, saw_imp_ref: bool&) {
    let end = sp.start + sp.len;
    if sp.start < 0 || end > m.insns.len {
        if m.imported_funcs > 0 { saw_imp_ref = true; }
        return;
    }
    for ip in sp.start..end {
        let ins = m.insns[ip];
        if ins.opcode == 0xD2 {
            if ins.a < m.imported_funcs { saw_imp_ref = true; }
            dce_mark_func(m, ins.a, live, work);
        }
    }
}

fn dce_seed_roots_imp(m: const wdec::Module&, live: u8[>..]&, work: i64[>..]&, saw_imp_ref: bool&) {
    if m.imported_funcs > 0 && m.imported_tables > 0 { saw_imp_ref = true; }
    if m.has_start { dce_mark_func(m, m.start_func, live, work); }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Func { dce_mark_func(m, ex.index, live, work); }
    }
    for el in m.elements {
        dce_scan_expr_imp(m, el.offset_expr, live, work, saw_imp_ref);
        for k in el.items_start..el.items_start + el.items_len {
            if k >= 0 && k < m.elem_exprs.len {
                dce_scan_expr_imp(m, m.elem_exprs[k], live, work, saw_imp_ref);
            } else if m.imported_funcs > 0 {
                saw_imp_ref = true;
            }
        }
    }
    for g in m.globals { dce_scan_expr_imp(m, g.init, live, work, saw_imp_ref); }
    for t in m.tables { if t.has_init { dce_scan_expr_imp(m, t.init, live, work, saw_imp_ref); } }
    for d in m.data { dce_scan_expr_imp(m, d.offset_expr, live, work, saw_imp_ref); }
}

fn dce_seed_roots(m: const wdec::Module&, live: u8[>..]&, work: i64[>..]&) {
    var unused = false;
    dce_seed_roots_imp(m, live, work, unused);
}

// Compute reachable defined bodies from decoded instructions.
fn x64_compute_live_decoded(m: const wdec::Module&, live: u8[>..]&) {
    live.clear();
    live.resize(m.bodies.len, 0);
    if m.bodies.len == 0 { return; }
    var work: i64[>..] = [];
    dce_seed_roots(m, live, work);
    var head: i64 = 0;
    while head < work.len {
        let bi = work[head];
        head += 1;
        let body = m.bodies[bi];
        for ip in body.insns_start..body.insns_start + body.insns_len {
            let op = m.insns[ip].opcode;
            if op == 0x10 || op == 0x12 || op == 0xD2 {
                dce_mark_func(m, m.insns[ip].a, live, work);
            }
        }
    }
}

fn dce_uleb32(raw: const u8[:], p: i64&, end: i64) -> u32, bool {
    var v: u32 = 0;
    var s: u32 = 0;
    while p < end {
        let b = raw[p];
        p += 1;
        if s == 28 && ((b & 0x80) != 0 || (b & 0x7F) > 0x0F) { return 0, false; }
        v |= ((b & 0x7F) as u32) << s;
        if (b & 0x80) == 0 { return v, true; }
        s += 7;
    }
    return 0, false;
}

fn dce_skip_leb64(raw: const u8[:], p: i64&, end: i64) -> bool {
    var cnt: i64 = 0;
    while p < end && cnt < 10 {
        let b = raw[p];
        p += 1;
        cnt += 1;
        if (b & 0x80) == 0 { return true; }
    }
    return false;
}

fn dce_skip_memarg(raw: const u8[:], p: i64&, end: i64) -> bool {
    let align, ok1 = dce_uleb32(raw, p, end);
    if !ok1 { return false; }
    if (align & 0x40) != 0 {
        let _, okm = dce_uleb32(raw, p, end);
        if !okm { return false; }
    }
    return dce_skip_leb64(raw, p, end);
}

// Fast conservative raw-Wasm call/ref.func scanner for parallel compilation.
// Returns false on any unknown/GC/exception opcode so caller marks all live.
fn dce_scan_raw_body(raw: const u8[:], m: const wdec::Module&, bi: i64,
                     live: u8[>..]&, work: i64[>..]&, saw_imp_ref: bool&) -> bool {
    let sp = m.bodies[bi].body_span;
    var p = sp.start;
    let end = sp.end;
    if p < 0 || end > raw.len || p >= end { return false; }
    let n_decls, ok0 = dce_uleb32(raw, p, end);
    if !ok0 { return false; }
    for _ in 0..n_decls {
        let _, okc = dce_uleb32(raw, p, end);
        if !okc || p >= end { return false; }
        let vt = raw[p];
        p += 1;
        if vt == 0x63 || vt == 0x64 { return false; }
    }
    while p < end {
        let op = raw[p];
        p += 1;
        if (op >= 0x45 && op <= 0xC4) || op == 0x0B || op == 0x05 || op == 0x1A
            || op == 0x00 || op == 0x01 || op == 0x0F || op == 0x1B || op == 0xD1 {
            continue;
        }
        if (op >= 0x20 && op <= 0x26) || op == 0x0C || op == 0x0D || op == 0x3F || op == 0x40 || op == 0x14 || op == 0x15 {
            if p < end && raw[p] < 0x80 { p += 1; continue; }
            let _, oka = dce_uleb32(raw, p, end);
            if !oka { return false; }
            continue;
        }
        if op == 0x41 || op == 0x42 {
            if p < end && raw[p] < 0x80 { p += 1; continue; }
            if p + 1 < end && raw[p + 1] < 0x80 { p += 2; continue; }
            if !dce_skip_leb64(raw, p, end) { return false; }
            continue;
        }
        if op >= 0x28 && op <= 0x3E {
            if p + 1 < end && raw[p] < 0x40 && raw[p + 1] < 0x80 { p += 2; continue; }
            if !dce_skip_memarg(raw, p, end) { return false; }
            continue;
        }
        if op == 0x10 || op == 0x12 || op == 0xD2 {
            var fidx: u32 = 0;
            if p < end && raw[p] < 0x80 {
                fidx = raw[p];
                p += 1;
            } else {
                let fv, okf = dce_uleb32(raw, p, end);
                if !okf { return false; }
                fidx = fv;
            }
            if op == 0xD2 && fidx < m.imported_funcs { saw_imp_ref = true; }
            dce_mark_func(m, fidx, live, work);
            continue;
        }
        if op == 0x02 || op == 0x03 || op == 0x04 {
            if p >= end { return false; }
            let bt = raw[p];
            if bt < 0x80 && bt != 0x63 && bt != 0x64 { p += 1; continue; }
            if bt == 0x63 || bt == 0x64 { return false; }
            if !dce_skip_leb64(raw, p, end) { return false; }
            continue;
        }
        if op == 0x11 || op == 0x13 {
            let _, ok1 = dce_uleb32(raw, p, end);
            let _, ok2 = dce_uleb32(raw, p, end);
            if !ok1 || !ok2 { return false; }
            continue;
        }
        if op == 0x0E {
            let cnt, okc = dce_uleb32(raw, p, end);
            if !okc { return false; }
            for _ in 0..cnt + 1 {
                if p < end && raw[p] < 0x80 { p += 1; continue; }
                let _, okl = dce_uleb32(raw, p, end);
                if !okl { return false; }
            }
            continue;
        }
        if op == 0x1C {
            let cnt, okc = dce_uleb32(raw, p, end);
            if !okc { return false; }
            for _ in 0..cnt {
                if p >= end { return false; }
                let vt = raw[p];
                p += 1;
                if vt == 0x63 || vt == 0x64 { return false; }
            }
            continue;
        }
        if op == 0x43 {
            p += 4;
            if p > end { return false; }
            continue;
        }
        if op == 0x44 {
            p += 8;
            if p > end { return false; }
            continue;
        }
        if op == 0xD0 {
            if p >= end || raw[p] == 0x63 || raw[p] == 0x64 { return false; }
            if !dce_skip_leb64(raw, p, end) { return false; }
            continue;
        }
        if op == 0xFC {
            let sub, oks = dce_uleb32(raw, p, end);
            if !oks { return false; }
            if sub <= 7 { continue; }
            if sub == 8 || sub == 10 || sub == 12 || sub == 14 {
                let _, ok1 = dce_uleb32(raw, p, end);
                let _, ok2 = dce_uleb32(raw, p, end);
                if !ok1 || !ok2 { return false; }
                continue;
            }
            if sub == 9 || sub == 11 || sub == 13 || (sub >= 15 && sub <= 17) {
                let _, ok1 = dce_uleb32(raw, p, end);
                if !ok1 { return false; }
                continue;
            }
            return false;
        }
        if op == 0xFD {
            let sub, oks = dce_uleb32(raw, p, end);
            if !oks { return false; }
            if sub <= 11 || sub == 92 || sub == 93 {
                if !dce_skip_memarg(raw, p, end) { return false; }
                continue;
            }
            if sub == 12 || sub == 13 {
                p += 16;
                if p > end { return false; }
                continue;
            }
            if sub >= 21 && sub <= 34 {
                p += 1;
                if p > end { return false; }
                continue;
            }
            if sub >= 84 && sub <= 91 {
                if !dce_skip_memarg(raw, p, end) { return false; }
                p += 1;
                if p > end { return false; }
                continue;
            }
            if sub <= 276 { continue; }
            return false;
        }
        if op == 0xFE {
            let sub, oks = dce_uleb32(raw, p, end);
            if !oks { return false; }
            if sub == 3 {
                p += 1;
                if p > end { return false; }
                continue;
            }
            if sub <= 2 || (sub >= 16 && sub <= 78) {
                if !dce_skip_memarg(raw, p, end) { return false; }
                continue;
            }
            return false;
        }
        return false;
    }
    return true;
}

// Check whether table 0 is never mutated by any instruction (decoded module).
fn x64_table0_immutable_decoded(m: const wdec::Module&) -> bool {
    if m.tables.len == 0 || m.imported_tables > 0 { return false; }
    if m.tables[0].ty.limits.min == 0 || m.tables[0].ty.limits.min > 64 { return false; }
    for ins in m.insns {
        let op = ins.opcode;
        if op == 0x26 && ins.a == 0 { return false; }
        if op == 0xFC0C && ins.b == 0 { return false; } // table.init (a=elem, b=dst_table)
        if op == 0xFC0E && ins.a == 0 { return false; } // table.copy (a=dst_table, b=src_table)
        if op == 0xFC0F && ins.a == 0 { return false; } // table.grow
        if op == 0xFC11 && ins.a == 0 { return false; } // table.fill
    }
    return true;
}

// Conservative raw-Wasm check matching `x64_table0_immutable_decoded` for parallel mode.
fn x64_table0_immutable_raw(raw: const u8[:], m: const wdec::Module&) -> bool {
    if m.tables.len == 0 || m.imported_tables > 0 { return false; }
    if m.tables[0].ty.limits.min == 0 || m.tables[0].ty.limits.min > 64 { return false; }
    for bi in 0..m.bodies.len {
        let sp = m.bodies[bi].body_span;
        var p = sp.start;
        let end = sp.end;
        if p < 0 || end > raw.len || p >= end { return false; }
        let n_decls, ok0 = dce_uleb32(raw, p, end);
        if !ok0 { return false; }
        for _ in 0..n_decls {
            let _, okc = dce_uleb32(raw, p, end);
            if !okc || p >= end { return false; }
            let vt = raw[p];
            p += 1;
            if vt == 0x63 || vt == 0x64 { return false; }
        }
        while p < end {
            let op = raw[p];
            p += 1;
            if op == 0x00 || op == 0x01 || op == 0x05 || op == 0x0B || op == 0x0F ||
               op == 0x1A || op == 0x1B || (op >= 0x45 && op <= 0xC4) || op == 0xD1 {
                continue;
            }
            if op == 0x26 {
                let tidx, okt = dce_uleb32(raw, p, end);
                if !okt || tidx == 0 { return false; }
                continue;
            }
            if op == 0x10 || op == 0x12 || op == 0xD2 || op == 0x0C || op == 0x0D ||
               op == 0x14 || op == 0x15 || (op >= 0x20 && op <= 0x25) || op == 0x3F || op == 0x40 {
                let _, oka = dce_uleb32(raw, p, end);
                if !oka { return false; }
                continue;
            }
            if op == 0x02 || op == 0x03 || op == 0x04 {
                if p >= end { return false; }
                let bt = raw[p];
                if bt == 0x63 || bt == 0x64 { return false; }
                if !dce_skip_leb64(raw, p, end) { return false; }
                continue;
            }
            if op == 0x11 || op == 0x13 {
                let _, ok1 = dce_uleb32(raw, p, end);
                let _, ok2 = dce_uleb32(raw, p, end);
                if !ok1 || !ok2 { return false; }
                continue;
            }
            if op == 0x0E {
                let cnt, okc = dce_uleb32(raw, p, end);
                if !okc { return false; }
                for _ in 0..cnt + 1 {
                    let _, okl = dce_uleb32(raw, p, end);
                    if !okl { return false; }
                }
                continue;
            }
            if op == 0x1C {
                let cnt, okc = dce_uleb32(raw, p, end);
                if !okc { return false; }
                for _ in 0..cnt {
                    if p >= end { return false; }
                    let vt = raw[p];
                    p += 1;
                    if vt == 0x63 || vt == 0x64 { return false; }
                }
                continue;
            }
            if op >= 0x28 && op <= 0x3E {
                if !dce_skip_memarg(raw, p, end) { return false; }
                continue;
            }
            if op == 0x41 || op == 0x42 {
                if !dce_skip_leb64(raw, p, end) { return false; }
                continue;
            }
            if op == 0x43 { p += 4; if p > end { return false; } continue; }
            if op == 0x44 { p += 8; if p > end { return false; } continue; }
            if op == 0xD0 {
                if p >= end || raw[p] == 0x63 || raw[p] == 0x64 { return false; }
                if !dce_skip_leb64(raw, p, end) { return false; }
                continue;
            }
            if op == 0xFC {
                let sub, oks = dce_uleb32(raw, p, end);
                if !oks { return false; }
                if sub <= 7 { continue; }
                if sub == 8 || sub == 10 || sub == 12 || sub == 14 {
                    let a1, ok1 = dce_uleb32(raw, p, end);
                    let a2, ok2 = dce_uleb32(raw, p, end);
                    if !ok1 || !ok2 { return false; }
                    if (sub == 12 && a2 == 0) || (sub == 14 && a1 == 0) { return false; }
                    continue;
                }
                if sub == 9 || sub == 11 || sub == 13 || (sub >= 15 && sub <= 17) {
                    let a1, ok1 = dce_uleb32(raw, p, end);
                    if !ok1 { return false; }
                    if (sub == 15 || sub == 17) && a1 == 0 { return false; }
                    continue;
                }
                return false;
            }
            if op == 0xFD {
                let sub, oks = dce_uleb32(raw, p, end);
                if !oks { return false; }
                if sub <= 11 || sub == 92 || sub == 93 {
                    if !dce_skip_memarg(raw, p, end) { return false; }
                    continue;
                }
                if sub == 12 || sub == 13 { p += 16; if p > end { return false; } continue; }
                if sub >= 21 && sub <= 34 { p += 1; if p > end { return false; } continue; }
                if sub >= 84 && sub <= 91 {
                    if !dce_skip_memarg(raw, p, end) { return false; }
                    p += 1;
                    if p > end { return false; }
                    continue;
                }
                if sub <= 276 { continue; }
                return false;
            }
            if op == 0xFE {
                let sub, oks = dce_uleb32(raw, p, end);
                if !oks { return false; }
                if sub == 3 { p += 1; if p > end { return false; } continue; }
                if sub <= 2 || (sub >= 16 && sub <= 78) {
                    if !dce_skip_memarg(raw, p, end) { return false; }
                    continue;
                }
                return false;
            }
            return false;
        }
    }
    return true;
}

// Compute reachable defined bodies (and whether any imported function is referenced via ref.func)
// from raw Wasm bytes (for parallel mode). Must be called before m.insns is cleared.
fn x64_compute_live_raw_imp(raw: const u8[:], m: const wdec::Module&, live: u8[>..]&, has_imp_ref: bool&) {
    live.clear();
    live.resize(m.bodies.len, 0);
    has_imp_ref = false;
    if m.bodies.len == 0 {
        if m.imported_funcs > 0 && m.imported_tables > 0 { has_imp_ref = true; }
        return;
    }
    var work: i64[>..] = [];
    dce_seed_roots_imp(m, live, work, has_imp_ref);
    var head: i64 = 0;
    while head < work.len {
        let bi = work[head];
        head += 1;
        if !dce_scan_raw_body(raw, m, bi, live, work, has_imp_ref) {
            for i in 0..live.len { live[i] = 1; }
            if m.imported_funcs > 0 { has_imp_ref = true; }
            return;
        }
    }
}

fn x64_compute_live_raw(raw: const u8[:], m: const wdec::Module&, live: u8[>..]&) {
    var unused = false;
    x64_compute_live_raw_imp(raw, m, live, unused);
}

// Compute canonical body index for identical live Wasm bodies from raw bytes (Wasm-level ICF).
fn x64_compute_canon_raw(raw: const u8[:], m: const wdec::Module&, live: const u8[:], canon: i32[>..]&) {
    let nb = m.bodies.len;
    canon.clear();
    canon.resize(nb, -1);
    if nb < 2 {
        for bi in 0..nb { canon[bi] = bi as i32; }
        return;
    }
    var tsz: i64 = 16;
    while tsz < nb * 2 { tsz <<= 1; }
    let mask = tsz - 1;
    var tab: i32[>..] = [];
    tab.resize(tsz, -1);
    for bi in 0..nb {
        canon[bi] = bi as i32;
        if live.len == nb && live[bi] == 0 { continue; }
        let sp = m.bodies[bi].body_span;
        if sp.start < 0 || sp.end > raw.len || sp.end - sp.start < 4 { continue; }
        let ti = m.functions[bi];
        var h: u64 = 14695981039346656037 ^ (ti as u64);
        h *= 1099511628211;
        h ^= (sp.end - sp.start) as u64;
        h *= 1099511628211;
        var p = sp.start;
        while p + 8 <= sp.end {
            h ^= binary::u64le(raw, p);
            h *= 1099511628211;
            p += 8;
        }
        while p < sp.end {
            h ^= raw[p] as u64;
            h *= 1099511628211;
            p += 1;
        }
        var slot = (h as! i64) & mask;
        loop {
            let cur = tab[slot];
            if cur < 0 {
                tab[slot] = bi as i32;
                break;
            }
            let cbi = cur as i64;
            let csp = m.bodies[cbi].body_span;
            if m.functions[cbi] == ti && (csp.end - csp.start) == (sp.end - sp.start) {
                var same = true;
                let n = sp.end - sp.start;
                var k: i64 = 0;
                while k + 8 <= n {
                    if binary::u64le(raw, sp.start + k) != binary::u64le(raw, csp.start + k) { same = false; break; }
                    k += 8;
                }
                if same {
                    while k < n {
                        if raw[sp.start + k] != raw[csp.start + k] { same = false; break; }
                        k += 1;
                    }
                }
                if same {
                    canon[bi] = cur;
                    break;
                }
            }
            slot = (slot + 1) & mask;
        }
    }
}

// Compute canonical body index for identical live decoded bodies (post-inlining safe).
fn x64_compute_canon_decoded(m: const wdec::Module&, live: const u8[:], canon: i32[>..]&) {
    let nb = m.bodies.len;
    canon.clear();
    canon.resize(nb, -1);
    if nb < 2 {
        for bi in 0..nb { canon[bi] = bi as i32; }
        return;
    }
    var tsz: i64 = 16;
    while tsz < nb * 2 { tsz <<= 1; }
    let mask = tsz - 1;
    var tab: i32[>..] = [];
    tab.resize(tsz, -1);
    for bi in 0..nb {
        canon[bi] = bi as i32;
        if live.len == nb && live[bi] == 0 { continue; }
        let b = m.bodies[bi];
        if b.insns_len < 2 { continue; }
        // Skip bodies with br_table/catch/resume pool indices (rare; avoid deep pool equality).
        var has_pool = false;
        var h: u64 = 14695981039346656037 ^ (m.functions[bi] as u64);
        h *= 1099511628211;
        h ^= b.locals_len as u64;
        h *= 1099511628211;
        h ^= b.insns_len as u64;
        h *= 1099511628211;
        for ip in b.insns_start..(b.insns_start + b.insns_len) {
            let ins = m.insns[ip];
            if ins.opcode == 0x0E || ins.opcode == 0x1F || (ins.opcode >= 0xE3 && ins.opcode <= 0xE5) {
                has_pool = true;
                break;
            }
            h ^= (ins.opcode as u64) ^ ((ins.a as u64) << 16) ^ ((ins.b as u64) << 40) ^ ins.u64_val ^ ins.u64_val2;
            h *= 1099511628211;
        }
        if has_pool { continue; }
        var slot = (h as! i64) & mask;
        loop {
            let cur = tab[slot];
            if cur < 0 {
                tab[slot] = bi as i32;
                break;
            }
            let cbi = cur as i64;
            let cb = m.bodies[cbi];
            if m.functions[cbi] == m.functions[bi] && cb.locals_len == b.locals_len && cb.insns_len == b.insns_len {
                var same = true;
                for l in 0..b.locals_len {
                    if m.local_types[b.locals_start + l].kind != m.local_types[cb.locals_start + l].kind {
                        same = false; break;
                    }
                }
                if same {
                    for k in 0..b.insns_len {
                        let x = m.insns[b.insns_start + k];
                        let y = m.insns[cb.insns_start + k];
                        if x.opcode != y.opcode || x.a != y.a || x.b != y.b
                            || x.u64_val != y.u64_val || x.u64_val2 != y.u64_val2 || x.aux != y.aux {
                            same = false; break;
                        }
                    }
                }
                if same {
                    canon[bi] = cur;
                    break;
                }
            }
            slot = (slot + 1) & mask;
        }
    }
}
