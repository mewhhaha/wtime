namespace waot;

import std;
import types.types;
import decode.module;

fn dce_mark_func(m: const wdec::Module&, fidx: u32, live: u8[>..]&, work: i64[>..]&) {
    if fidx < m.imported_funcs { return; }
    let bi = (fidx - m.imported_funcs) as i64;
    if bi >= m.bodies.len || live[bi] != 0 { return; }
    live[bi] = 1;
    work.push(bi);
}

fn dce_scan_expr(m: const wdec::Module&, sp: wdec::ExprSpan, live: u8[>..]&, work: i64[>..]&) {
    let end = sp.start + sp.len;
    if sp.start < 0 || end > m.insns.len { return; }
    for ip in sp.start..end {
        let ins = m.insns[ip];
        if ins.opcode == 0xD2 { dce_mark_func(m, ins.a, live, work); }
    }
}

fn dce_seed_roots(m: const wdec::Module&, live: u8[>..]&, work: i64[>..]&) {
    if m.has_start { dce_mark_func(m, m.start_func, live, work); }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Func { dce_mark_func(m, ex.index, live, work); }
    }
    for el in m.elements {
        dce_scan_expr(m, el.offset_expr, live, work);
        for k in el.items_start..el.items_start + el.items_len {
            if k >= 0 && k < m.elem_exprs.len {
                dce_scan_expr(m, m.elem_exprs[k], live, work);
            }
        }
    }
    for g in m.globals { dce_scan_expr(m, g.init, live, work); }
    for t in m.tables { if t.has_init { dce_scan_expr(m, t.init, live, work); } }
    for d in m.data { dce_scan_expr(m, d.offset_expr, live, work); }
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
                     live: u8[>..]&, work: i64[>..]&) -> bool {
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
        if op == 0x10 || op == 0x12 || op == 0xD2 {
            let fidx, okf = dce_uleb32(raw, p, end);
            if !okf { return false; }
            dce_mark_func(m, fidx, live, work);
            continue;
        }
        if op == 0x02 || op == 0x03 || op == 0x04 {
            if p >= end { return false; }
            let bt = raw[p];
            if bt == 0x63 || bt == 0x64 { return false; }
            if !dce_skip_leb64(raw, p, end) { return false; }
            continue;
        }
        if op == 0x0C || op == 0x0D || op == 0x14 || op == 0x15 ||
           (op >= 0x20 && op <= 0x26) || op == 0x3F || op == 0x40 {
            let _, oka = dce_uleb32(raw, p, end);
            if !oka { return false; }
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

// Compute reachable defined bodies from raw Wasm bytes (for parallel mode).
// Must be called before m.insns is cleared by guard-func scanning.
fn x64_compute_live_raw(raw: const u8[:], m: const wdec::Module&, live: u8[>..]&) {
    live.clear();
    live.resize(m.bodies.len, 0);
    if m.bodies.len == 0 { return; }
    var work: i64[>..] = [];
    dce_seed_roots(m, live, work);
    var head: i64 = 0;
    while head < work.len {
        let bi = work[head];
        head += 1;
        if !dce_scan_raw_body(raw, m, bi, live, work) {
            for i in 0..live.len { live[i] = 1; }
            return;
        }
    }
}
