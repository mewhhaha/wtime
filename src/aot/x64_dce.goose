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

// Whether the host of a library can give it a reference to one of its own imported functions, which it then can put in a
// table: as an argument, as the result of an import, or in a global. Such a function changes registers that others preserve.
fn x64_host_gives_imports(m: const wdec::Module&) -> bool {
    if m.imported_funcs == 0 { return false; }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Global {
            if ex.index >= m.imported_globals {
                let ty = m.globals[ex.index - m.imported_globals].ty;
                if ty.mutable && dce_is_funcref(ty.value) { return true; }
            }
            continue;
        }
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let tid, ok = wdec::mod_func_type_idx(m, ex.index);
        if !ok { return true; }
        let ty = m.subtypes[tid];
        for i in ty.len1 { if dce_is_funcref(m.val_types[ty.start1 + i]) { return true; } }
    }
    for f in m.imported_funcs {
        let tid, ok = wdec::mod_func_type_idx(m, f);
        if !ok { return true; }
        let ty = m.subtypes[tid];
        for i in ty.len2 { if dce_is_funcref(m.val_types[ty.start2 + i]) { return true; } }
    }
    return false;
}

fn dce_is_funcref(vt: wtype::ValType) -> bool {
    let k = vt.ref_type.heap.kind;
    return vt.kind == wtype::ValKind.Ref && (k == wtype::HeapKind.Func || k == wtype::HeapKind.Defined || k == wtype::HeapKind.ExactDefined);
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
    if m.imported_funcs > 0 && m.imported_tables > 0 || x64_host_gives_imports(m) { saw_imp_ref = true; }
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

// Fast opcode class lookup table for `dce_scan_raw_body`:
//   0 = 0-byte immediate (continue)
//   1 = 1 uleb32 immediate (local/global/table/br/memory)
//   2 = 1 sleb64 immediate (i32.const / i64.const)
//   3 = memarg (loads/stores 0x28..0x3E)
//   4 = call / return_call / ref.func (0x10, 0x12, 0xD2)
//   5 = blocktype (0x02, 0x03, 0x04)
//   6 = special / multi-byte / prefix (0x0E, 0x11, 0x13, 0x1C, 0x43, 0x44, 0xD0, 0xFC, 0xFD, 0xFE, other)
const DCE_OP_KIND: u8[256] = [
    // 0x00..0x0F: 00,01=0; 02,03,04=5; 05=0; 06..0A=6; 0B=0; 0C,0D=1; 0E=6; 0F=0
    0, 0, 5, 5, 5, 0, 6, 6, 6, 6, 6, 0, 1, 1, 6, 0,
    // 0x10..0x1F: 10=4; 11=6; 12=4; 13=6; 14,15=1; 16..19=6; 1A,1B=0; 1C=6; 1D..1F=6
    4, 6, 4, 6, 1, 1, 6, 6, 6, 6, 0, 0, 6, 6, 6, 6,
    // 0x20..0x2F: 20..26=1; 27=6; 28..2F=3
    1, 1, 1, 1, 1, 1, 1, 6, 3, 3, 3, 3, 3, 3, 3, 3,
    // 0x30..0x3F: 30..3E=3; 3F=1
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 1,
    // 0x40..0x4F: 40=1; 41,42=2; 43,44=6; 45..4F=0
    1, 2, 2, 6, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    // 0x50..0xBF: all 0-byte immediate numeric ops
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    // 0xC0..0xCF: C0..C4=0; C5..CF=6
    0, 0, 0, 0, 0, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
    // 0xD0..0xDF: D0=6; D1=0; D2=4; D3..DF=6
    6, 0, 4, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
    // 0xE0..0xFF: all special/unknown
    6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
    6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
];

struct TailEdge { from: i64, to: i64 }
struct CallEdge { from: i32, to: i32, looped: bool }

// How much a function is likely to do: the bytes of its loops, or half of all without a loop, for each call in them. A call
// that never returns, as to report a failed check, does not count.
struct BusyBody { body: i64, score: i64, blocks: i64 }

// Fast conservative raw-Wasm call/ref.func scanner for parallel compilation.
// Returns false on any unknown/GC/exception opcode so caller marks all live.
// `tails` collects the return_call edges between defined bodies.
// The flags of a live function: 1, LIVE_LOOP if it has a loop, and from LIVE_BLOCKS on its blocks, loops and ifs divided
// by 8, at most 63. x64_pick_busy changes LIVE_LOOP in large programs.
const LIVE_LOOP: u8 = 2;
const LIVE_BLOCKS: u32 = 2;

fn dce_scan_raw_body(raw: const u8[:], m: const wdec::Module&, bi: i64,
                     live: u8[>..]&, work: i64[>..]&, saw_imp_ref: bool&, tails: TailEdge[>..]&, busy: BusyBody[>..]&, edges: CallEdge[>..]&) -> bool {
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
    let imp_funcs = m.imported_funcs;
    let nbodies = m.bodies.len;
    var blocks: i64 = 0;
    var flags = live[bi];
    var open: i64 = 0;
    var loop_open: i64 = -1; // what was open when the outermost loop started
    var loop_from: i64 = 0;
    var loop_bytes: i64 = 0;
    var calls: i64 = 0;
    var loop_calls: i64 = 0;
    while p < end {
        let op = raw[p];
        p += 1;
        let kind = DCE_OP_KIND[op];
        if kind == 1 {
            if p + 1 < end {
                if raw[p] < 0x80 { p += 1; continue; }
                if raw[p + 1] < 0x80 { p += 2; continue; }
            } else if p < end && raw[p] < 0x80 {
                p += 1; continue;
            }
            let _, oka = dce_uleb32(raw, p, end);
            if !oka { return false; }
            continue;
        }
        if kind == 0 {
            if op == 0x0B {
                if open == loop_open { loop_bytes += p - loop_from; loop_open = -1; }
                open -= 1;
            }
            continue;
        }
        if kind == 2 {
            if p + 2 < end {
                if raw[p] < 0x80 { p += 1; continue; }
                if raw[p + 1] < 0x80 { p += 2; continue; }
                if raw[p + 2] < 0x80 { p += 3; continue; }
            } else if p < end && raw[p] < 0x80 {
                p += 1; continue;
            } else if p + 1 < end && raw[p + 1] < 0x80 {
                p += 2; continue;
            }
            if !dce_skip_leb64(raw, p, end) { return false; }
            continue;
        }
        if kind == 3 {
            if p + 2 < end && raw[p] < 0x40 {
                if raw[p + 1] < 0x80 { p += 2; continue; }
                if raw[p + 2] < 0x80 { p += 3; continue; }
            } else if p + 1 < end && raw[p] < 0x40 && raw[p + 1] < 0x80 {
                p += 2; continue;
            }
            if !dce_skip_memarg(raw, p, end) { return false; }
            continue;
        }
        if kind == 4 {
            var fidx: u32 = 0;
            if p + 1 < end {
                let b0 = raw[p];
                if b0 < 0x80 {
                    fidx = b0;
                    p += 1;
                } else if raw[p + 1] < 0x80 {
                    fidx = ((b0 & 0x7F) as u32) | ((raw[p + 1] as u32) << 7);
                    p += 2;
                } else {
                    let fv, okf = dce_uleb32(raw, p, end);
                    if !okf { return false; }
                    fidx = fv;
                }
            } else if p < end && raw[p] < 0x80 {
                fidx = raw[p];
                p += 1;
            } else {
                let fv, okf = dce_uleb32(raw, p, end);
                if !okf { return false; }
                fidx = fv;
            }
            if op == 0xD2 && fidx < imp_funcs { saw_imp_ref = true; }
            if op != 0xD2 && (p >= end || raw[p] != 0) { calls += 1; if loop_open >= 0 { loop_calls += 1; } }
            if fidx >= imp_funcs {
                let tbi = (fidx - imp_funcs) as i64;
                if op == 0x12 { tails.push(TailEdge { from: bi, to: tbi }); }
                if op != 0xD2 && tbi < nbodies { edges.push(CallEdge { from: bi as! i32, to: tbi as! i32, looped: loop_open >= 0 }); }
                if tbi < nbodies && live[tbi] == 0 {
                    live[tbi] = 1;
                    work.push(tbi);
                }
            }
            continue;
        }
        if kind == 5 {
            if p >= end { return false; }
            blocks += 1;
            open += 1;
            if op == 0x03 {
                flags |= LIVE_LOOP;
                if loop_open < 0 { loop_open = open; loop_from = p; }
            }
            let bt = raw[p];
            if bt < 0x80 && bt != 0x63 && bt != 0x64 { p += 1; continue; }
            if bt == 0x63 || bt == 0x64 { return false; }
            if !dce_skip_leb64(raw, p, end) { return false; }
            continue;
        }
        if op == 0xFD {
            var sub: u32 = 0;
            if p < end && raw[p] < 0x80 {
                sub = raw[p];
                p += 1;
            } else {
                let sv, oks = dce_uleb32(raw, p, end);
                if !oks { return false; }
                sub = sv;
            }
            if sub <= 11 || sub == 92 || sub == 93 {
                if p + 2 < end && raw[p] < 0x40 {
                    if raw[p + 1] < 0x80 { p += 2; continue; }
                    if raw[p + 2] < 0x80 { p += 3; continue; }
                } else if p + 1 < end && raw[p] < 0x40 && raw[p + 1] < 0x80 {
                    p += 2; continue;
                }
                if !dce_skip_memarg(raw, p, end) { return false; }
                continue;
            }
            if sub >= 21 && sub <= 34 {
                p += 1;
                if p > end { return false; }
                continue;
            }
            if sub == 12 || sub == 13 {
                p += 16;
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
        if op == 0x11 || op == 0x13 {
            let _, ok1 = dce_uleb32(raw, p, end);
            let _, ok2 = dce_uleb32(raw, p, end);
            if !ok1 || !ok2 { return false; }
            calls += 1;
            if loop_open >= 0 { loop_calls += 1; }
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
    let score = if flags & LIVE_LOOP != 0 { loop_bytes / (loop_calls + 1) } else { (end - sp.start) / 2 / (calls + 1) };
    if score >= BUSY_LEAST { busy.push(BusyBody { body: bi, score: score, blocks: blocks }); }
    blocks /= 8;
    live[bi] = flags | (((if blocks > 63 { 63 } else { blocks }) << LIVE_BLOCKS) as! u8);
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
// False means a body was not understood: everything is live and `tails` is incomplete.
fn x64_compute_live_raw_imp(raw: const u8[:], m: const wdec::Module&, live: u8[>..]&, has_imp_ref: bool&, tails: TailEdge[>..]&, busy: BusyBody[>..]&, edges: CallEdge[>..]&) -> bool {
    live.clear();
    live.resize(m.bodies.len, 0);
    has_imp_ref = false;
    if m.bodies.len == 0 {
        if m.imported_funcs > 0 && m.imported_tables > 0 { has_imp_ref = true; }
        return true;
    }
    var work: i64[>..] = [];
    dce_seed_roots_imp(m, live, work, has_imp_ref);
    var head: i64 = 0;
    while head < work.len {
        let bi = work[head];
        head += 1;
        if !dce_scan_raw_body(raw, m, bi, live, work, has_imp_ref, tails, busy, edges) {
            for i in 0..live.len { live[i] = 1; }
            if m.imported_funcs > 0 { has_imp_ref = true; }
            return false;
        }
    }
    return true;
}

fn x64_compute_live_raw(raw: const u8[:], m: const wdec::Module&, live: u8[>..]&) {
    var unused = false;
    var tails: TailEdge[>..] = [];
    var busy: BusyBody[>..] = [];
    var edges: CallEdge[>..] = [];
    let _ = x64_compute_live_raw_imp(raw, m, live, unused, tails, busy, edges);
}

// Leaves LIVE_LOOP to the functions of a program of more than X64_DEEP_BYTES that go through the optimizing generator: the
// busiest ones, until the time for that is used up. In a smaller program that is every function with a loop.
fn x64_pick_busy(live: u8[>..]&, busy: BusyBody[>..]&, keep: bool = false, most: i64 = BUSY_BLOCKS) {
    if !keep { for i in 0..live.len { live[i] &= ~LIVE_LOOP; } }
    sort(busy[..]) { a, b => a.score > b.score || a.score == b.score && a.body < b.body };
    var left = most;
    for x in busy {
        if x.blocks > left || live[x.body] & LIVE_LOOP != 0 { continue; }
        left -= x.blocks;
        live[x.body] |= LIVE_LOOP;
    }
}
const BUSY_LEAST: i64 = 150;

// Leaves LIVE_LOOP to the functions of a library that go through the optimizing generator. Unlike a program from goosew, a
// library often spends its time in functions without a loop that are called from many places. So this estimates how often
// each function runs from the calls in the module, and takes the busiest for their size until `share` percent of the code
// or CALLED_BYTES are used up.
fn x64_pick_called(m: const wdec::Module&, live: u8[>..]&, edges: const CallEdge[:], share: i64) {
    let n = live.len;
    var runs: f64[>..] = [];
    runs.resize(n, 1.0);
    var next: f64[>..] = [];
    for _ in 0..CALLED_ROUNDS {
        next.clear();
        next.resize(n, 1.0);
        // What nothing calls runs once, and the others as often as their callers say.
        for e in edges { next[e.to] = 0.0; }
        for e in edges { next[e.to] += if e.looped { runs[e.from] } else { runs[e.from] * 0.25 }; }
        for x, i in next { runs[i] = min(x, 1e9); }
    }
    var order: BusyBody[>..] = [];
    var left: i64 = 0;
    for bi in 0..n {
        if live[bi] == 0 { continue; }
        let size = m.bodies[bi].body_span.end - m.bodies[bi].body_span.start;
        let often = runs[bi];
        live[bi] &= ~LIVE_LOOP;
        left += size;
        order.push(BusyBody { body: bi, score: min(often * often * 1e6 / ((size + 100) as f64), 1e18) as! i64, blocks: size });
    }
    sort(order[..]) { a, b => a.score > b.score || a.score == b.score && a.body < b.body };
    left = min(left * share / 100, CALLED_BYTES);
    for x in order {
        if x.blocks > left { continue; }
        left -= x.blocks;
        live[x.body] |= LIVE_LOOP;
    }
}
const CALLED_ROUNDS: i64 = 6;
const CALLED_SHARE: i64 = 40;
const CALLED_BYTES: i64 = 1800000; // so that the time for this does not grow with the library
const BUSY_BLOCKS: i64 = 5000;
const BUSY_LIBRARY: i64 = 12000;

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
    // Fast pre-filter: only byte-hash bodies whose (type_idx, body_len) occurs >= 2 times.
    var pair_ti: u32[>..] = [];
    var pair_len: i64[>..] = [];
    var pair_cnt: u8[>..] = [];
    pair_ti.resize(tsz, 0);
    pair_len.resize(tsz, -1);
    pair_cnt.resize(tsz, 0);
    var any_dup_pair = false;
    for bi in 0..nb {
        canon[bi] = bi as i32;
        if live.len == nb && live[bi] == 0 { continue; }
        let sp = m.bodies[bi].body_span;
        let blen = sp.end - sp.start;
        if sp.start < 0 || sp.end > raw.len || blen < 4 { continue; }
        let ti = m.functions[bi];
        var ph: u64 = ((ti as u64) * 2654435761) ^ ((blen as u64) * 11400714819323198485);
        var slot = ((ph ^ (ph >> 32)) as! i64) & mask;
        loop {
            if pair_len[slot] < 0 {
                pair_ti[slot] = ti;
                pair_len[slot] = blen;
                pair_cnt[slot] = 1;
                break;
            }
            if pair_ti[slot] == ti && pair_len[slot] == blen {
                if pair_cnt[slot] == 1 { pair_cnt[slot] = 2; any_dup_pair = true; }
                break;
            }
            slot = (slot + 1) & mask;
        }
    }
    if !any_dup_pair { return; }
    var tab: i32[>..] = [];
    tab.resize(tsz, -1);
    for bi in 0..nb {
        if live.len == nb && live[bi] == 0 { continue; }
        let sp = m.bodies[bi].body_span;
        let blen = sp.end - sp.start;
        if sp.start < 0 || sp.end > raw.len || blen < 4 { continue; }
        let ti = m.functions[bi];
        var ph: u64 = ((ti as u64) * 2654435761) ^ ((blen as u64) * 11400714819323198485);
        var pslot = ((ph ^ (ph >> 32)) as! i64) & mask;
        var is_dup = false;
        loop {
            if pair_len[pslot] < 0 { break; }
            if pair_ti[pslot] == ti && pair_len[pslot] == blen {
                is_dup = pair_cnt[pslot] >= 2;
                break;
            }
            pslot = (pslot + 1) & mask;
        }
        if !is_dup { continue; }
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
