namespace waot;

import std;
import types.types;
import decode.module;
import aot.library;

// Recognize affine loops reading from a read-only host view (memory >= 1) so
// both the C and x64 backends can version the loop behind one entry range guard.

const HR_MAX_LOOP_INSNS: i64 = 896;

struct HrSum {
    bias: u32 = 0,
    n_locals: i64 = 0,
    l0: u32 = 0,
    l1: u32 = 0,
    l2: u32 = 0,
}

fn hr_sum_const(b: u32) -> HrSum {
    return HrSum { bias: b, .. };
}

fn hr_sum_local(id: u32) -> HrSum {
    return HrSum { bias: 0, n_locals: 1, l0: id, .. };
}

fn hr_sum_get(s: HrSum, i: i64) -> u32 {
    if i == 0 { return s.l0; }
    if i == 1 { return s.l1; }
    return s.l2;
}

fn hr_sum_has(s: HrSum, id: u32) -> bool {
    for i in 0..s.n_locals {
        if hr_sum_get(s, i) == id { return true; }
    }
    return false;
}

fn hr_sum_push(s: HrSum, id: u32) -> HrSum, bool {
    if s.n_locals >= 3 || hr_sum_has(s, id) { return s, false; }
    var out = s;
    if out.n_locals == 0 { out.l0 = id; }
    else if out.n_locals == 1 { out.l1 = id; }
    else { out.l2 = id; }
    out.n_locals += 1;
    return out, true;
}

fn hr_sum_plus(a: HrSum, b: HrSum) -> HrSum, bool {
    let sum64 = (a.bias as u64) + (b.bias as u64);
    if sum64 > 0xFFFFFFFF { return HrSum {}, false; }
    var out = a;
    out.bias = sum64 as! u32;
    for i in 0..b.n_locals {
        let next, ok = hr_sum_push(out, hr_sum_get(b, i));
        if !ok { return HrSum {}, false; }
        out = next;
    }
    return out, true;
}

fn hr_sum_without(s: HrSum, cursor: u32) -> HrSum, bool {
    var out = HrSum { bias: s.bias, .. };
    var found = false;
    for i in 0..s.n_locals {
        let id = hr_sum_get(s, i);
        if id == cursor && !found {
            found = true;
        } else {
            let next, ok = hr_sum_push(out, id);
            if !ok { return HrSum {}, false; }
            out = next;
        }
    }
    return out, found;
}

const HR_FK_UNK: u8 = 0;
const HR_FK_SUM: u8 = 1;
const HR_FK_SUB: u8 = 2;
const HR_FK_LESS: u8 = 3;
const HR_FK_EITHER: u8 = 4;
const HR_FK_GE: u8 = 5;

struct HrBound {
    is_sub: bool = false,
    sum: HrSum = HrSum {},
    from: u32 = 0,
    amount: u32 = 0,
}

struct HrLess {
    left: HrBound = HrBound {},
    right: HrBound = HrBound {},
}

struct HrFact {
    kind: u8 = 0,
    origin: i64 = -1,
    base_h: i64 = -1,
    bound: HrBound = HrBound {},
    less1: HrLess = HrLess {},
    less2: HrLess = HrLess {},
}

fn hr_fact_sum(s: HrSum, origin: i64 = -1, base_h: i64 = -1) -> HrFact {
    return HrFact { kind: HR_FK_SUM, origin: origin, base_h: base_h, bound: HrBound { is_sub: false, sum: s, .. }, .. };
}

struct HrEnd {
    key: u32 = 0,
    bias: u32 = 0,
    n_locals: i64 = 0,
    locals: u32[8] = [0; 8],
}

fn hr_end_add(ends: HrEnd[>..]&, key: u32, extra: HrSum, width: u32, headroom: u32) -> bool {
    let end64 = (extra.bias as u64) + (width as u64);
    if end64 > 0xFFFFFFFF { return false; }
    let end32 = end64 as! u32;
    let over: u32 = if end32 > headroom { end32 - headroom } else { 0 };
    var idx: i64 = -1;
    for i in 0..ends.len {
        if ends[i].key == key { idx = i; break; }
    }
    if idx < 0 {
        idx = ends.len;
        ends.push(HrEnd { key: key, .. });
    }
    if over > ends[idx].bias { ends[idx].bias = over; }
    for j in 0..extra.n_locals {
        let lid = hr_sum_get(extra, j);
        var dup = false;
        for k in 0..ends[idx].n_locals {
            if ends[idx].locals[k] == lid { dup = true; break; }
        }
        if !dup {
            if ends[idx].n_locals >= 8 { return false; }
            ends[idx].locals[ends[idx].n_locals] = lid;
            ends[idx].n_locals += 1;
        }
    }
    return true;
}

struct HrRead {
    offset: i64 = 0,
    memory: u32 = 0,
    address: HrSum = HrSum {},
}

struct HrGuard {
    start: i64 = 0,
    end: i64 = 0,
    pops_cond: bool = true,
}

root struct HrPlan {
    valid: bool = false,
    is_counted: bool = false,
    end: i64 = 0,
    head: i64 = 0,
    head_cond_start: i64 = -1,
    cursor: u32 = 0,
    cutoff: u32 = 0,
    counter: u32 = 0,
    headroom: u32 = 0,
    stride: u32 = 0,
    reads: HrRead[>..] = [],
    guards: HrGuard[>..] = [],
    views: HrEnd[>..] = [],
    spans: HrEnd[>..] = [],
}

fn hr_region_end(m: const wdec::Module&, base: i64, limit: i64, start: i64) -> i64 {
    var depth: i64 = 1;
    var off = start + 1;
    while off < limit {
        let op = m.insns[base + off].opcode;
        if op == 2 || op == 3 || op == 4 || op == 0x1f { depth += 1; }
        else if op == 0x0b {
            depth -= 1;
            if depth == 0 { return off; }
        }
        off += 1;
    }
    return -1;
}

fn hr_exits_loop(m: const wdec::Module&, base: i64, start: i64, end: i64) -> bool {
    var last = end - 1;
    if last < start { return false; }
    if m.insns[base + last].opcode == 5 {
        last -= 1;
        if last < start { return false; }
    }
    let br = m.insns[base + last];
    if br.opcode != 0x0c || br.a < 2 { return false; }
    for off in start..last {
        let op = m.insns[base + off].opcode;
        if op == 0 || (op >= 2 && op <= 0x13) || op == 0x1f { return false; }
    }
    return true;
}

fn hr_simple_arity(op: u16) -> i64, i64, bool {
    if op == 1 { return 0, 0, true; }
    if op == 0x1a || op == 0x24 { return 1, 0, true; }
    if op == 0x1b || op == 0x1c { return 3, 1, true; }
    if op == 0x23 || op == 0x3f || (op >= 0x42 && op <= 0x44) || op == 0xd0 || op == 0xd2 || op == 0xfd0c {
        return 0, 1, true;
    }
    if (op >= 0x28 && op <= 0x35) || op == 0x45 || op == 0x50 || op == 0xd1
        || (op >= 0x67 && op <= 0x69) || (op >= 0x79 && op <= 0x7b)
        || (op >= 0x8b && op <= 0x91) || (op >= 0x99 && op <= 0x9f)
        || (op >= 0xa7 && op <= 0xc4) {
        return 1, 1, true;
    }
    if op >= 0x36 && op <= 0x3e { return 2, 0, true; }
    if (op >= 0x46 && op <= 0x4f) || (op >= 0x51 && op <= 0x66)
        || (op >= 0x6a && op <= 0x78) || (op >= 0x7c && op <= 0x8a)
        || (op >= 0x92 && op <= 0x98) || (op >= 0xa0 && op <= 0xa6) {
        return 2, 1, true;
    }
    if op >= 0xfd00 && op <= 0xfdff {
        let sub = op & 0xff;
        if sub == 0x0b || (sub >= 0x58 && sub <= 0x5b) { return 2, 0, true; }
        if sub == 0x52 { return 3, 1, true; }
        if (sub <= 0x0a) || (sub >= 0x0f && sub <= 0x16) || sub == 0x18 || sub == 0x19
            || sub == 0x1b || sub == 0x1d || sub == 0x1f || sub == 0x21
            || sub == 0x53 || (sub >= 0x5c && sub <= 0x64) || sub == 0x83 || sub == 0x84
            || sub == 0xa3 || sub == 0xa4 || sub == 0xc3 || sub == 0xc4 || wdec::simd_unary(op) {
            return 1, 1, true;
        }
        return 2, 1, true;
    }
    return 0, 0, false;
}

fn hr_process(stack: HrFact[>..]&, lfacts: HrFact[>..]&, ins: wdec::Instruction, off: i64, last_effect: i64&) -> bool {
    let op = ins.opcode;
    if op == 0x20 {
        let id = ins.a as i64;
        if id >= lfacts.len { return false; }
        let bh = stack.len;
        var f = lfacts[id];
        if f.kind != HR_FK_UNK {
            f.origin = off;
            f.base_h = bh;
            stack.push(f);
        } else {
            stack.push(hr_fact_sum(hr_sum_local(ins.a), off, bh));
        }
        return true;
    }
    if op == 0x21 || op == 0x22 {
        if stack.len == 0 || (ins.a as i64) >= lfacts.len { return false; }
        var v = stack.pop();
        v.origin = -1;
        v.base_h = -1;
        lfacts[ins.a] = v;
        last_effect = off;
        if op == 0x22 { stack.push(v); }
        return true;
    }
    if op == 0x41 {
        let bh = stack.len;
        stack.push(hr_fact_sum(hr_sum_const(ins.a), off, bh));
        return true;
    }
    if op == 0x6a || op == 0x6b {
        if stack.len < 2 { return false; }
        let r = stack.pop();
        let l = stack.pop();
        var orig: i64 = -1;
        var bh: i64 = -1;
        if l.origin >= 0 && r.origin >= 0 && l.base_h == stack.len && last_effect < l.origin {
            orig = l.origin;
            bh = l.base_h;
        }
        if l.kind == HR_FK_SUM && r.kind == HR_FK_SUM {
            if op == 0x6a {
                let s, ok = hr_sum_plus(l.bound.sum, r.bound.sum);
                if ok { stack.push(hr_fact_sum(s, orig, bh)); return true; }
            } else {
                if l.bound.sum.bias == 0 && l.bound.sum.n_locals == 1 && r.bound.sum.n_locals == 0 {
                    stack.push(HrFact {
                        kind: HR_FK_SUB,
                        origin: orig,
                        base_h: bh,
                        bound: HrBound { is_sub: true, from: l.bound.sum.l0, amount: r.bound.sum.bias, .. },
                        ..
                    });
                    return true;
                }
            }
        }
        stack.push(HrFact { origin: orig, base_h: bh, .. });
        return true;
    }
    if op == 0x49 || op == 0x4b || op == 0x4d || op == 0x4f {
        if stack.len < 2 { return false; }
        let r = stack.pop();
        let l = stack.pop();
        var orig: i64 = -1;
        var bh: i64 = -1;
        if l.origin >= 0 && r.origin >= 0 && l.base_h == stack.len && last_effect < l.origin {
            orig = l.origin;
            bh = l.base_h;
        }
        if (l.kind == HR_FK_SUM || l.kind == HR_FK_SUB) && (r.kind == HR_FK_SUM || r.kind == HR_FK_SUB) {
            if op == 0x49 {
                stack.push(HrFact { kind: HR_FK_LESS, origin: orig, base_h: bh, less1: HrLess { left: l.bound, right: r.bound }, .. });
            } else if op == 0x4b {
                stack.push(HrFact { kind: HR_FK_LESS, origin: orig, base_h: bh, less1: HrLess { left: r.bound, right: l.bound }, .. });
            } else if op == 0x4f {
                stack.push(HrFact { kind: HR_FK_GE, origin: orig, base_h: bh, less1: HrLess { left: l.bound, right: r.bound }, .. });
            } else {
                stack.push(HrFact { kind: HR_FK_GE, origin: orig, base_h: bh, less1: HrLess { left: r.bound, right: l.bound }, .. });
            }
            return true;
        }
        stack.push(HrFact { origin: orig, base_h: bh, .. });
        return true;
    }
    if op == 0x72 {
        if stack.len < 2 { return false; }
        let r = stack.pop();
        let l = stack.pop();
        var orig: i64 = -1;
        var bh: i64 = -1;
        if l.origin >= 0 && r.origin >= 0 && l.base_h == stack.len && last_effect < l.origin {
            orig = l.origin;
            bh = l.base_h;
        }
        if l.kind == HR_FK_LESS && r.kind == HR_FK_LESS {
            stack.push(HrFact { kind: HR_FK_EITHER, origin: orig, base_h: bh, less1: l.less1, less2: r.less1, .. });
            return true;
        }
        stack.push(HrFact { origin: orig, base_h: bh, .. });
        return true;
    }
    let pops, pushes, ok = hr_simple_arity(op);
    if !ok || stack.len < pops { return false; }
    last_effect = off;
    stack.resize(stack.len - pops, HrFact {});
    for _ in 0..pushes { stack.push(HrFact {}); }
    return true;
}

fn hr_pick_cursor(
    s: HrSum,
    is_i32: const bool[:],
    write_count: const i64[:],
    write_pos: const i64[:],
    counter: u32,
    head_end: i64,
    total_locals: i64,
) -> u32, bool {
    var found = false;
    var cid: u32 = 0;
    for i in 0..s.n_locals {
        let lid = hr_sum_get(s, i);
        if (lid as i64) >= total_locals || !is_i32[lid] { return 0, false; }
        let wc = write_count[lid];
        if wc == 0 { continue; }
        if wc == 1 && !found && lid != counter && write_pos[lid] > head_end {
            found = true;
            cid = lid;
        } else {
            return 0, false;
        }
    }
    return cid, found;
}

fn hr_check_guard_pair(sz: HrLess, last: HrLess) -> u32, u32, HrSum, bool {
    if sz.left.is_sub || sz.right.is_sub || !last.left.is_sub || last.right.is_sub {
        return 0, 0, HrSum {}, false;
    }
    if sz.left.sum.bias != 0 || sz.left.sum.n_locals != 1 || sz.right.sum.n_locals != 0 {
        return 0, 0, HrSum {}, false;
    }
    let len = sz.left.sum.l0;
    let amount = sz.right.sum.bias;
    if len == last.left.from && amount == last.left.amount && amount > 0 {
        return len, amount, last.right.sum, true;
    }
    return 0, 0, HrSum {}, false;
}

fn hr_guarded_access(f: HrFact) -> u32, u32, HrSum, bool {
    if f.kind != HR_FK_EITHER { return 0, 0, HrSum {}, false; }
    let l1, a1, s1, ok1 = hr_check_guard_pair(f.less1, f.less2);
    if ok1 { return l1, a1, s1, true; }
    return hr_check_guard_pair(f.less2, f.less1);
}

fn hr_plan_loop(
    m: const wdec::Module&,
    bi: i64,
    ip: i64,
    roles: const u8[:],
    out: HrPlan&,
) -> bool {
    out.valid = false;
    var has_ro = false;
    for i in 1..roles.len { if roles[i] == VIEW_RO { has_ro = true; break; } }
    if !has_ro { return false; }

    let body = m.bodies[bi];
    let body_end = body.insns_start + body.insns_len;
    if m.insns[ip].opcode != 0x03 || (m.insns[ip].u64_val as! i64) != -64 { return false; }
    let rem = body_end - ip;
    let limit = if rem < HR_MAX_LOOP_INSNS { rem } else { HR_MAX_LOOP_INSNS };
    let end = hr_region_end(m, ip, limit, 0);
    if end < 2 { return false; }
    let latch = end - 1;
    if m.insns[ip + latch].opcode != 0x0c || m.insns[ip + latch].a != 0 { return false; }

    let ft = m.subtypes[m.functions[bi]];
    let total_locals = ft.len1 + body.locals_len;
    var is_i32: bool[>..] = [];
    is_i32.resize(total_locals, false);
    for i in 0..ft.len1 {
        is_i32[i] = m.val_types[ft.start1 + i].kind == wtype::ValKind.I32;
    }
    for i in 0..body.locals_len {
        is_i32[ft.len1 + i] = m.local_types[body.locals_start + i].kind == wtype::ValKind.I32;
    }

    var write_count: i64[>..] = [];
    var write_pos: i64[>..] = [];
    write_count.resize(total_locals, 0);
    write_pos.resize(total_locals, -1);

    var depth: i64 = 0;
    for off in 1..end {
        let ins = m.insns[ip + off];
        let op = ins.opcode;
        if op == 2 || op == 3 || op == 4 { depth += 1; }
        else if op == 0x0b { depth -= 1; }
        else if (op == 0x0c || op == 0x0d) && (ins.a as i64) == depth && off != latch { return false; }
        else if op == 0x21 || op == 0x22 {
            let lid = ins.a as i64;
            if lid >= total_locals { return false; }
            write_count[lid] += 1;
            write_pos[lid] = off;
        } else if op == 0x10 {
            if depth == 0 || m.imports.len != 0 { return false; }
        } else if (op >= 6 && op <= 10) || op == 0x0e || (op >= 0x11 && op <= 0x19) || op == 0x1f || op == 0x40 {
            return false;
        }
    }

    var stack: HrFact[>..] = [];
    var lfacts: HrFact[>..] = [];
    lfacts.resize(total_locals, HrFact {});
    var last_effect: i64 = 0;

    var off: i64 = 1;
    while off < latch && m.insns[ip + off].opcode != 4 {
        if !hr_process(stack, lfacts, m.insns[ip + off], off, last_effect) { return false; }
        off += 1;
    }
    if off >= latch || stack.len != 1 { return false; }
    let head = off;
    if (m.insns[ip + head].u64_val as! i64) != -64 { return false; }
    let cmp = stack.pop();
    let head_end = hr_region_end(m, ip, limit, head);
    if head_end < 0 || !hr_exits_loop(m, ip, head + 1, head_end) {
        return false;
    }

    var is_counted = false;
    var has_cursor = false;
    var cursor: u32 = 0;
    var cutoff: u32 = 0;
    var counter: u32 = 0;
    var headroom: u32 = 0;
    var cursor_write: i64 = -1;
    var head_cond_start: i64 = -1;

    if cmp.kind == HR_FK_LESS && !cmp.less1.left.is_sub && !cmp.less1.right.is_sub {
        let lim = cmp.less1.left.sum;
        let start = cmp.less1.right.sum;
        if lim.bias != 0 || lim.n_locals != 1 { return false; }
        cutoff = lim.l0;
        if (cutoff as i64) >= total_locals || !is_i32[cutoff] || write_count[cutoff] != 0 { return false; }
        if start.n_locals != 1 || start.bias < 1 || start.bias > 0x7FFFFFFF { return false; }
        cursor = start.l0;
        headroom = start.bias;
        if (cursor as i64) >= total_locals || !is_i32[cursor] || write_count[cursor] != 1 || cursor == cutoff {
            return false;
        }
        cursor_write = write_pos[cursor];
        if cursor_write <= head_end { return false; }
        has_cursor = true;
        if cmp.origin >= 0 && cmp.base_h == 0 && last_effect < cmp.origin {
            head_cond_start = cmp.origin;
        }
    } else if cmp.kind == HR_FK_GE && !cmp.less1.left.is_sub && !cmp.less1.right.is_sub {
        let cnt = cmp.less1.left.sum;
        let lim = cmp.less1.right.sum;
        if cnt.bias != 0 || cnt.n_locals != 1 || lim.bias != 0 || lim.n_locals != 1 { return false; }
        counter = cnt.l0;
        cutoff = lim.l0;
        if (counter as i64) >= total_locals || !is_i32[counter] || write_count[counter] != 1 || write_pos[counter] <= head_end {
            return false;
        }
        if (cutoff as i64) >= total_locals || !is_i32[cutoff] || write_count[cutoff] != 0 || counter == cutoff {
            return false;
        }
        is_counted = true;
        headroom = 0;
    } else {
        return false;
    }

    out.is_counted = is_counted;
    out.end = end;
    out.head = head;
    out.head_cond_start = head_cond_start;
    out.cursor = cursor;
    out.cutoff = cutoff;
    out.counter = counter;
    out.headroom = headroom;
    out.stride = 0;
    out.reads.clear();
    out.guards.clear();
    out.views.clear();
    out.spans.clear();

    last_effect = head_end;
    off = head_end + 1;
    while off < latch {
        let ins = m.insns[ip + off];
        let op = ins.opcode;
        if op == 2 || op == 3 || op == 4 {
            let rend = hr_region_end(m, ip, limit, off);
            if rend < 0 { return false; }
            if op == 4 {
                if stack.len == 0 { return false; }
                let cond = stack.pop();
                let then_len = if rend > off + 1 && m.insns[ip + rend - 1].opcode == 5 { rend - off - 2 } else { rend - off - 1 };
                if (ins.u64_val as! i64) == -64 && then_len == 1 && m.insns[ip + off + 1].opcode == 0 {
                    let g_len, g_w, g_at, g_ok = hr_guarded_access(cond);
                    if g_ok && (g_len as i64) < total_locals && is_i32[g_len] && write_count[g_len] == 0 {
                        if !has_cursor && is_counted {
                            let cid, cok = hr_pick_cursor(g_at, is_i32, write_count, write_pos, counter, head_end, total_locals);
                            if cok {
                                cursor = cid;
                                cursor_write = write_pos[cid];
                                has_cursor = true;
                            }
                        }
                        if has_cursor && off < cursor_write {
                            let extra, w_ok = hr_sum_without(g_at, cursor);
                            if w_ok {
                                var all_inv = true;
                                for j in 0..extra.n_locals {
                                    let lid = hr_sum_get(extra, j);
                                    if (lid as i64) >= total_locals || !is_i32[lid] || write_count[lid] != 0 {
                                        all_inv = false;
                                        break;
                                    }
                                }
                                if all_inv && hr_end_add(out.views, g_len, extra, g_w, headroom) {
                                    if cond.origin >= 0 && cond.base_h == stack.len && last_effect < cond.origin {
                                        out.guards.push(HrGuard { start: cond.origin, end: rend, pops_cond: false });
                                    } else {
                                        out.guards.push(HrGuard { start: off, end: rend, pops_cond: true });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let bt = ins.u64_val as! i64;
            var a_len: i64 = 0;
            var r_len: i64 = 0;
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE || bt < 0 {
                if bt != -64 { r_len = 1; }
            } else {
                a_len = m.subtypes[bt].len1;
                r_len = m.subtypes[bt].len2;
            }
            if stack.len < a_len { return false; }
            stack.resize(stack.len - a_len, HrFact {});
            for _ in 0..r_len { stack.push(HrFact {}); }
            for k in (off + 1)..rend {
                let ki = m.insns[ip + k];
                if ki.opcode == 0x21 || ki.opcode == 0x22 {
                    lfacts[ki.a] = HrFact {};
                }
            }
            last_effect = rend;
            off = rend;
        } else if op == 0xfd00 {
            if stack.len == 0 { return false; }
            let addr_fact = stack.pop();
            stack.push(HrFact {});
            last_effect = off;
            let mem = ins.b;
            if (mem as i64) < roles.len && roles[mem] == VIEW_RO
                && addr_fact.kind == HR_FK_SUM && ins.u64_val <= 0xFFFFFFFF {
                if !has_cursor && is_counted {
                    let cid, cok = hr_pick_cursor(addr_fact.bound.sum, is_i32, write_count, write_pos, counter, head_end, total_locals);
                    if cok {
                        cursor = cid;
                        cursor_write = write_pos[cid];
                        has_cursor = true;
                    }
                }
                if has_cursor && off < cursor_write {
                    let extra0, w_ok = hr_sum_without(addr_fact.bound.sum, cursor);
                    if w_ok {
                        var all_inv = true;
                        for j in 0..extra0.n_locals {
                            let lid = hr_sum_get(extra0, j);
                            if (lid as i64) >= total_locals || !is_i32[lid] || write_count[lid] != 0 {
                                all_inv = false;
                                break;
                            }
                        }
                        let new_bias = (extra0.bias as u64) + ins.u64_val;
                        if all_inv && new_bias <= 0xFFFFFFFF {
                            var extra = extra0;
                            extra.bias = new_bias as! u32;
                            if hr_end_add(out.spans, mem, extra, 16, headroom) {
                                out.reads.push(HrRead { offset: off, memory: mem, address: extra });
                            } else { return false; }
                        }
                    }
                }
            }
        } else {
            if !hr_process(stack, lfacts, ins, off, last_effect) { return false; }
        }
        off += 1;
    }

    if !has_cursor || out.reads.len == 0 || stack.len != 0 { return false; }
    let upd = lfacts[cursor];
    if upd.kind != HR_FK_SUM || upd.bound.sum.n_locals != 1 || upd.bound.sum.l0 != cursor {
        return false;
    }
    if upd.bound.sum.bias < 1 || upd.bound.sum.bias > 0x7FFFFFFF { return false; }
    if is_counted {
        if cursor == counter { return false; }
        let cupd = lfacts[counter];
        if cupd.kind != HR_FK_SUM || cupd.bound.sum.n_locals != 1 || cupd.bound.sum.l0 != counter || cupd.bound.sum.bias != 1 {
            return false;
        }
    }
    out.cursor = cursor;
    out.stride = upd.bound.sum.bias;
    out.valid = true;
    return true;
}

fn hr_find_read(plan: const HrPlan&, off: i64) -> i64 {
    for i in 0..plan.reads.len {
        if plan.reads[i].offset == off { return i; }
    }
    return -1;
}

fn hr_find_guard(plan: const HrPlan&, off: i64) -> i64 {
    for i in 0..plan.guards.len {
        if plan.guards[i].start == off { return i; }
    }
    return -1;
}
