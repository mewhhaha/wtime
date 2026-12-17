namespace waot;

import std;
import types.types;
import decode.module;
import aot.library;
import aot.host_range;

// Recognize affine or bounded loops reading from a read-only host view (memory >= 1) so
// both the C and x64 backends can version the loop behind one entry range guard.

const CHR_MAX_LOOP_INSNS: i64 = 2048;

struct CHrSum {
    bias: u32 = 0,
    extra_max: u64 = 0,
    n_locals: i64 = 0,
    l0: u32 = 0,
    l1: u32 = 0,
    l2: u32 = 0,
}

fn chr_sum_const(b: u32) -> CHrSum {
    return CHrSum { bias: b, .. };
}

fn chr_sum_local(id: u32) -> CHrSum {
    return CHrSum { bias: 0, n_locals: 1, l0: id, .. };
}

fn chr_sum_bounded(mx: u32) -> CHrSum {
    return CHrSum { bias: 0, extra_max: mx as u64, .. };
}

fn chr_sum_as_local(s: const CHrSum&) -> u32, bool {
    if s.bias == 0 && s.extra_max == 0 && s.n_locals == 1 { return s.l0, true; }
    return 0, false;
}

fn chr_sum_as_const(s: const CHrSum&) -> u32, bool {
    if s.extra_max == 0 && s.n_locals == 0 { return s.bias, true; }
    return 0, false;
}

fn chr_sum_max_bias(s: const CHrSum&) -> u64, bool {
    let b = s.bias as u64;
    if s.extra_max > 0xFFFFFFFFFFFFFFFF - b { return 0, false; }
    return b + s.extra_max, true;
}

fn chr_sum_get(s: const CHrSum&, i: i64) -> u32 {
    if i == 0 { return s.l0; }
    if i == 1 { return s.l1; }
    return s.l2;
}

fn chr_sum_has(s: const CHrSum&, id: u32) -> bool {
    for i in 0..s.n_locals {
        if chr_sum_get(s, i) == id { return true; }
    }
    return false;
}

fn chr_sum_push(s: CHrSum&, id: u32) -> bool {
    if s.n_locals >= 3 || chr_sum_has(s, id) { return false; }
    if s.n_locals == 0 { s.l0 = id; }
    else if s.n_locals == 1 { s.l1 = id; }
    else { s.l2 = id; }
    s.n_locals += 1;
    return true;
}

fn chr_sum_plus(a: const CHrSum&, b: const CHrSum&, out: CHrSum&) -> bool {
    let sum64 = (a.bias as u64) + (b.bias as u64);
    if sum64 > 0xFFFFFFFF { return false; }
    if b.extra_max > 0xFFFFFFFFFFFFFFFF - a.extra_max { return false; }
    out = a;
    out.bias = sum64 as! u32;
    out.extra_max = a.extra_max + b.extra_max;
    for i in 0..b.n_locals {
        if !chr_sum_push(out, chr_sum_get(b, i)) { return false; }
    }
    return true;
}

fn chr_sum_without(s: const CHrSum&, cursor: u32, out: CHrSum&) -> bool {
    out = CHrSum { bias: s.bias, extra_max: s.extra_max, .. };
    var found = false;
    for i in 0..s.n_locals {
        let id = chr_sum_get(s, i);
        if id == cursor && !found {
            found = true;
        } else {
            if !chr_sum_push(out, id) { return false; }
        }
    }
    return found;
}

const CHR_FK_UNK: u8 = 0;
const CHR_FK_SUM: u8 = 1;
const CHR_FK_SUB: u8 = 2;
const CHR_FK_LESS: u8 = 3;
const CHR_FK_EITHER: u8 = 4;
const CHR_FK_GE: u8 = 5;
const CHR_FK_BOUNDED: u8 = 6;
const CHR_FK_ISZERO: u8 = 7;

struct CHrBound {
    is_sub: bool = false,
    sum: CHrSum = CHrSum {},
    from: u32 = 0,
    amount: u32 = 0,
}

struct CHrLess {
    left: CHrBound = CHrBound {},
    right: CHrBound = CHrBound {},
}

struct CHrFact {
    kind: u8 = 0,
    origin: i64 = -1,
    base_h: i64 = -1,
    bound: CHrBound = CHrBound {},
    less1: CHrLess = CHrLess {},
    less2: CHrLess = CHrLess {},
    bmax: u32 = 0,
    has_local: bool = false,
    local: u32 = 0,
}

fn chr_push_sum(stack: CHrFact[>..]&, s: const CHrSum&, origin: i64 = -1, base_h: i64 = -1) {
    stack.push(CHrFact { kind: CHR_FK_SUM, origin: origin, base_h: base_h, bound: CHrBound { is_sub: false, sum: s, .. }, .. });
}

fn chr_fact_to_sum(f: const CHrFact&, out: CHrSum&, allow_bounded: bool = true) -> bool {
    if f.kind == CHR_FK_SUM { out = f.bound.sum; return true; }
    if allow_bounded && f.kind == CHR_FK_BOUNDED { out = chr_sum_bounded(f.bmax); return true; }
    return false;
}

fn chr_fact_as_local(f: const CHrFact&) -> u32, bool {
    if f.kind == CHR_FK_SUM { return chr_sum_as_local(f.bound.sum); }
    if f.kind == CHR_FK_BOUNDED && f.has_local { return f.local, true; }
    return 0, false;
}

fn chr_fact_as_const(f: const CHrFact&) -> u32, bool {
    if f.kind == CHR_FK_SUM { return chr_sum_as_const(f.bound.sum); }
    return 0, false;
}

fn chr_fact_bounded_max(f: const CHrFact&) -> u32, bool {
    if f.kind == CHR_FK_BOUNDED { return f.bmax, true; }
    if f.kind == CHR_FK_SUM { return chr_sum_as_const(f.bound.sum); }
    return 0, false;
}

struct CHrEnd {
    key: u32 = 0,
    cutoff: u32 = 0,
    bias: u64 = 0,
    n_locals: i64 = 0,
    locals: u32[8] = [0; 8],
}

fn chr_end_add(
    ends: CHrEnd[>..]&,
    key: u32,
    cutoff: u32,
    extra: const CHrSum&,
    mem_off: u64,
    width: u64,
    headroom: u64,
    allow_wide_bias: bool,
) -> bool {
    let mb, mb_ok = chr_sum_max_bias(extra);
    if !mb_ok || mem_off > 0xFFFFFFFFFFFFFFFF - mb { return false; }
    let t1 = mb + mem_off;
    if width > 0xFFFFFFFFFFFFFFFF - t1 { return false; }
    let end64 = t1 + width;
    if !allow_wide_bias && end64 > 0xFFFFFFFF { return false; }
    let over: u64 = if end64 > headroom { end64 - headroom } else { 0 };
    var idx: i64 = -1;
    for i in 0..ends.len {
        if ends[i].key == key && ends[i].cutoff == cutoff { idx = i; break; }
    }
    if idx < 0 {
        idx = ends.len;
        ends.push(CHrEnd { key: key, cutoff: cutoff, .. });
    }
    if over > ends[idx].bias { ends[idx].bias = over; }
    for j in 0..extra.n_locals {
        let lid = chr_sum_get(extra, j);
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

struct CHrRead {
    offset: i64 = 0,
    memory: u32 = 0,
    opcode: u16 = 0xfd00,
    mem_off: u32 = 0,
    address: CHrSum = CHrSum {},
}

struct CHrCursor {
    cursor: u32 = 0,
    cutoff: u32 = 0,
    headroom: u64 = 0,
    guard_end: i64 = 0,
    first_write: i64 = 0,
}

struct CHrGuard {
    start: i64 = 0,
    end: i64 = 0,
    pops_cond: bool = true,
}

root struct CHrPlan {
    valid: bool = false,
    is_counted: bool = false,
    is_direct_limit: bool = false,
    end: i64 = 0,
    head: i64 = 0,
    head_cond_start: i64 = -1,
    cursor: u32 = 0,
    cutoff: u32 = 0,
    counter: u32 = 0,
    headroom: u32 = 0,
    stride: u32 = 0,
    reads: CHrRead[>..] = [],
    guards: CHrGuard[>..] = [],
    views: CHrEnd[>..] = [],
    spans: CHrEnd[>..] = [],
}

fn chr_region_end(m: const wdec::Module&, base: i64, limit: i64, start: i64) -> i64 {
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

fn chr_split_if_arms(m: const wdec::Module&, base: i64, start: i64, end: i64) -> i64 {
    var depth: i64 = 0;
    for off in start..end {
        let op = m.insns[base + off].opcode;
        if op == 2 || op == 3 || op == 4 || op == 0x1f { depth += 1; }
        else if op == 0x0b { if depth > 0 { depth -= 1; } }
        else if op == 5 && depth == 0 { return off; }
    }
    return -1;
}

fn chr_exits_loop(m: const wdec::Module&, base: i64, start: i64, end: i64) -> bool {
    if end <= start { return false; }
    let last = end - 1;
    let br = m.insns[base + last];
    if br.opcode != 0x0c || br.a < 2 { return false; }
    for off in start..last {
        let op = m.insns[base + off].opcode;
        if op == 0 || (op >= 2 && op <= 0x13) || op == 0x1f { return false; }
    }
    return true;
}

fn chr_is_straight_line_block(m: const wdec::Module&, base: i64, start: i64, end: i64) -> bool {
    for off in start..end {
        let op = m.insns[base + off].opcode;
        if op == 0 || (op >= 2 && op <= 0x13) || op == 0x1f || op == 0x40 { return false; }
    }
    return true;
}

fn chr_load_width(op: u16) -> u64 {
    if op == 0xfd00 { return 16; }
    if op == 0x2c || op == 0x2d || op == 0x30 || op == 0x31 { return 1; }
    if op == 0x2e || op == 0x2f || op == 0x32 || op == 0x33 { return 2; }
    if op == 0x28 || op == 0x2a || op == 0x34 || op == 0x35 { return 4; }
    if op == 0x29 || op == 0x2b { return 8; }
    return 0;
}

fn chr_simple_arity(op: u16) -> i64, i64, bool {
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

fn chr_process(
    stack: CHrFact[>..]&,
    lfacts: CHrFact[>..]&,
    nonzero: bool[>..]&,
    ins: const wdec::Instruction&,
    off: i64,
    last_effect: i64&,
    allow_extended: bool,
) -> bool {
    let op = ins.opcode;
    if op == 0x20 {
        let id = ins.a as i64;
        if id >= lfacts.len { return false; }
        let bh = stack.len;
        var f = lfacts[id];
        if f.kind != CHR_FK_UNK {
            f.origin = off;
            f.base_h = bh;
            if f.kind == CHR_FK_BOUNDED {
                f.has_local = true;
                f.local = ins.a;
            }
            stack.push(f);
        } else {
            let sl = chr_sum_local(ins.a);
            chr_push_sum(stack, sl, off, bh);
        }
        return true;
    }
    if op == 0x21 || op == 0x22 {
        if stack.len == 0 || (ins.a as i64) >= lfacts.len { return false; }
        var v = stack.pop();
        v.origin = -1;
        v.base_h = -1;
        nonzero[ins.a] = false;
        var stored = v;
        if stored.kind == CHR_FK_BOUNDED {
            stored.has_local = false;
            stored.local = 0;
        }
        lfacts[ins.a] = stored;
        last_effect = off;
        if op == 0x22 {
            var pushed = v;
            if pushed.kind == CHR_FK_BOUNDED {
                pushed.has_local = true;
                pushed.local = ins.a;
            }
            stack.push(pushed);
        }
        return true;
    }
    if op == 0x41 {
        let bh = stack.len;
        let sc = chr_sum_const(ins.a);
        chr_push_sum(stack, sc, off, bh);
        return true;
    }
    if allow_extended && op == 0x45 {
        if stack.len == 0 { return false; }
        let v = stack.pop();
        let loc, ok = chr_fact_as_local(v);
        if ok { stack.push(CHrFact { kind: CHR_FK_ISZERO, local: loc, .. }); }
        else { stack.push(CHrFact {}); }
        return true;
    }
    if allow_extended && op == 0x46 {
        if stack.len < 2 { return false; }
        let r = stack.pop();
        let l = stack.pop();
        let lc, lok = chr_fact_as_const(l);
        let rc, rok = chr_fact_as_const(r);
        if lok && lc == 0 {
            let loc, ok = chr_fact_as_local(r);
            if ok { stack.push(CHrFact { kind: CHR_FK_ISZERO, local: loc, .. }); return true; }
        } else if rok && rc == 0 {
            let loc, ok = chr_fact_as_local(l);
            if ok { stack.push(CHrFact { kind: CHR_FK_ISZERO, local: loc, .. }); return true; }
        }
        stack.push(CHrFact {});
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
        if op == 0x6a {
            var ls = CHrSum {};
            var rs = CHrSum {};
            if chr_fact_to_sum(l, ls, allow_extended) && chr_fact_to_sum(r, rs, allow_extended) {
                var s = CHrSum {};
                if chr_sum_plus(ls, rs, s) { chr_push_sum(stack, s, orig, bh); return true; }
            }
        } else if l.kind == CHR_FK_SUM && r.kind == CHR_FK_SUM {
            let lloc, lok = chr_sum_as_local(l.bound.sum);
            let rconst, rok = chr_sum_as_const(r.bound.sum);
            if lok && rok {
                stack.push(CHrFact {
                    kind: CHR_FK_SUB,
                    origin: orig,
                    base_h: bh,
                    bound: CHrBound { is_sub: true, from: lloc, amount: rconst, .. },
                    ..
                });
                return true;
            }
        }
        stack.push(CHrFact { origin: orig, base_h: bh, .. });
        return true;
    }
    if allow_extended && (op == 0x67 || op == 0x69) {
        if stack.len == 0 { return false; }
        let _ = stack.pop();
        stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: 32, .. });
        return true;
    }
    if allow_extended && op == 0x68 {
        if stack.len == 0 { return false; }
        let val = stack.pop();
        var mx: u32 = 32;
        if val.kind == CHR_FK_BOUNDED && val.has_local && val.bmax > 0
            && (val.local as i64) < nonzero.len && nonzero[val.local] {
            var bit: u32 = 31;
            while bit > 0 && ((val.bmax >> bit) & 1) == 0 { bit -= 1; }
            mx = bit;
        }
        stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: mx, .. });
        return true;
    }
    if allow_extended && op == 0x71 {
        if stack.len < 2 { return false; }
        let r = stack.pop();
        let l = stack.pop();
        let lm, lok = chr_fact_bounded_max(l);
        let rm, rok = chr_fact_bounded_max(r);
        if lok && rok {
            stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: if lm < rm { lm } else { rm }, .. });
        } else if lok {
            stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: lm, .. });
        } else if rok {
            stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: rm, .. });
        } else {
            stack.push(CHrFact {});
        }
        return true;
    }
    if allow_extended && (op == 0xfd64 || op == 0xfd84 || op == 0xfda4 || op == 0xfdc4 || op == 0x2d || op == 0x2f) {
        if stack.len == 0 { return false; }
        let _ = stack.pop();
        let mx: u32 = if op == 0xfd64 || op == 0x2f { 65535 }
            else if op == 0xfd84 || op == 0x2d { 255 }
            else if op == 0xfda4 { 15 }
            else { 3 };
        stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: mx, .. });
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
        if (l.kind == CHR_FK_SUM || l.kind == CHR_FK_SUB) && (r.kind == CHR_FK_SUM || r.kind == CHR_FK_SUB) {
            if op == 0x49 {
                stack.push(CHrFact { kind: CHR_FK_LESS, origin: orig, base_h: bh, less1: CHrLess { left: l.bound, right: r.bound }, .. });
            } else if op == 0x4b {
                stack.push(CHrFact { kind: CHR_FK_LESS, origin: orig, base_h: bh, less1: CHrLess { left: r.bound, right: l.bound }, .. });
            } else if op == 0x4f {
                stack.push(CHrFact { kind: CHR_FK_GE, origin: orig, base_h: bh, less1: CHrLess { left: l.bound, right: r.bound }, .. });
            } else {
                stack.push(CHrFact { kind: CHR_FK_GE, origin: orig, base_h: bh, less1: CHrLess { left: r.bound, right: l.bound }, .. });
            }
            return true;
        }
        stack.push(CHrFact { origin: orig, base_h: bh, .. });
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
        if l.kind == CHR_FK_LESS && r.kind == CHR_FK_LESS {
            stack.push(CHrFact { kind: CHR_FK_EITHER, origin: orig, base_h: bh, less1: l.less1, less2: r.less1, .. });
            return true;
        }
        stack.push(CHrFact { origin: orig, base_h: bh, .. });
        return true;
    }
    let pops, pushes, ok = chr_simple_arity(op);
    if !ok || stack.len < pops { return false; }
    last_effect = off;
    stack.resize(stack.len - pops, CHrFact {});
    for _ in 0..pushes { stack.push(CHrFact {}); }
    return true;
}

fn chr_pick_cursor(
    s: const CHrSum&,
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
        let lid = chr_sum_get(s, i);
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

fn chr_check_guard_pair(sz: const CHrLess&, last: const CHrLess&, at_out: CHrSum&) -> u32, u32, bool {
    if sz.left.is_sub || sz.right.is_sub || !last.left.is_sub || last.right.is_sub {
        return 0, 0, false;
    }
    let len, lok = chr_sum_as_local(sz.left.sum);
    let amount, aok = chr_sum_as_const(sz.right.sum);
    if !lok || !aok { return 0, 0, false; }
    if len == last.left.from && amount == last.left.amount && amount > 0 {
        at_out = last.right.sum;
        return len, amount, true;
    }
    return 0, 0, false;
}

fn chr_guarded_access(f: const CHrFact&, at_out: CHrSum&) -> u32, u32, bool {
    if f.kind == CHR_FK_EITHER {
        let l1, a1, ok1 = chr_check_guard_pair(f.less1, f.less2, at_out);
        if ok1 { return l1, a1, true; }
        return chr_check_guard_pair(f.less2, f.less1, at_out);
    }
    if f.kind == CHR_FK_GE && !f.less1.left.is_sub && !f.less1.right.is_sub {
        let len, lok = chr_sum_as_local(f.less1.right.sum);
        if lok {
            at_out = f.less1.left.sum;
            return len, 1, true;
        }
    }
    if f.kind == CHR_FK_LESS && !f.less1.right.is_sub {
        if f.less1.left.is_sub && f.less1.left.amount > 0 {
            at_out = f.less1.right.sum;
            return f.less1.left.from, f.less1.left.amount, true;
        }
        if !f.less1.left.is_sub {
            let len, lok = chr_sum_as_local(f.less1.left.sum);
            if lok {
                at_out = f.less1.right.sum;
                return len, 0, true;
            }
        }
    }
    return 0, 0, false;
}

fn chr_match_direct_limit(
    cond: const CHrFact&,
    m: const wdec::Module&,
    ip: i64,
    then_s: i64,
    then_e: i64,
    else_s: i64,
    else_e: i64,
) -> u32, u32, bool {
    if cond.kind == CHR_FK_LESS && !cond.less1.left.is_sub && !cond.less1.right.is_sub {
        if else_s == else_e && chr_exits_loop(m, ip, then_s, then_e) {
            let cur, ok1 = chr_sum_as_local(cond.less1.right.sum);
            let cut, ok2 = chr_sum_as_local(cond.less1.left.sum);
            if ok1 && ok2 { return cur, cut, true; }
        }
    } else if cond.kind == CHR_FK_GE && !cond.less1.left.is_sub && !cond.less1.right.is_sub {
        // CHR_FK_GE { left: limit, right: start } represents start <= limit.
        if then_s == then_e && else_s < else_e && chr_exits_loop(m, ip, else_s, else_e) {
            let cur, ok1 = chr_sum_as_local(cond.less1.right.sum);
            let cut, ok2 = chr_sum_as_local(cond.less1.left.sum);
            if ok1 && ok2 { return cur, cut, true; }
        }
    }
    return 0, 0, false;
}

fn chr_match_direct_limit_br_if(cond: const CHrFact&) -> u32, u32, bool {
    if cond.kind == CHR_FK_LESS && !cond.less1.left.is_sub && !cond.less1.right.is_sub {
        let cur, ok1 = chr_sum_as_local(cond.less1.right.sum);
        let cut, ok2 = chr_sum_as_local(cond.less1.left.sum);
        if ok1 && ok2 { return cur, cut, true; }
    }
    return 0, 0, false;
}

fn chr_resolve_cursor(
    cursors: const CHrCursor[:],
    addr: const CHrSum&,
    off: i64,
    total_locals: i64,
    is_i32: const bool[:],
    write_count: const i64[:],
    extra_out: CHrSum&,
) -> u32, u64, bool {
    for c in cursors {
        if off > c.guard_end && off < c.first_write {
            if !chr_sum_without(addr, c.cursor, extra_out) { continue; }
            var all_inv = true;
            for j in 0..extra_out.n_locals {
                let lid = chr_sum_get(extra_out, j);
                if (lid as i64) >= total_locals || !is_i32[lid] || write_count[lid] != 0 {
                    all_inv = false;
                    break;
                }
            }
            if all_inv {
                return c.cutoff, c.headroom, true;
            }
        }
    }
    return 0, 0, false;
}

fn chr_has_cursor(cursors: const CHrCursor[:], cid: u32) -> bool {
    for c in cursors { if c.cursor == cid { return true; } }
    return false;
}

fn chr_plan_loop(
    m: const wdec::Module&,
    bi: i64,
    ip: i64,
    roles: const u8[:],
    out: CHrPlan&,
    allow_extended: bool = false,
) -> bool {
    out.valid = false;
    var has_ro = false;
    for i in 1..roles.len { if roles[i] == VIEW_RO { has_ro = true; break; } }
    if !has_ro { return false; }

    let body = m.bodies[bi];
    let body_end = body.insns_start + body.insns_len;
    if m.insns[ip].opcode != 0x03 || (m.insns[ip].u64_val as! i64) != -64 { return false; }
    let rem = body_end - ip;
    let limit = if rem < CHR_MAX_LOOP_INSNS { rem } else { CHR_MAX_LOOP_INSNS };
    let end = chr_region_end(m, ip, limit, 0);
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
    var first_write: i64[>..] = [];
    write_count.resize(total_locals, 0);
    write_pos.resize(total_locals, -1);
    first_write.resize(total_locals, 0x7FFFFFFF);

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
            if first_write[lid] == 0x7FFFFFFF { first_write[lid] = off; }
        } else if op == 0x10 {
            if depth == 0 || m.imports.len != 0 { return false; }
        } else if (op >= 6 && op <= 10) || op == 0x0e || (op >= 0x11 && op <= 0x19) || op == 0x1f || op == 0x40 {
            return false;
        }
    }

    var stack: CHrFact[>..] = [];
    var lfacts: CHrFact[>..] = [];
    var nonzero: bool[>..] = [];
    lfacts.resize(total_locals, CHrFact {});
    nonzero.resize(total_locals, false);
    var last_effect: i64 = 0;

    var off: i64 = 1;
    while off < latch && m.insns[ip + off].opcode != 4 && !(allow_extended && m.insns[ip + off].opcode == 0x0d && m.insns[ip + off].a >= 1) {
        if !chr_process(stack, lfacts, nonzero, m.insns[ip + off], off, last_effect, allow_extended) { return false; }
        off += 1;
    }
    if off >= latch || stack.len != 1 { return false; }
    let head = off;
    let head_is_br_if = m.insns[ip + head].opcode == 0x0d;
    if !head_is_br_if && (m.insns[ip + head].u64_val as! i64) != -64 { return false; }
    let cmp = stack.pop();
    let head_end = if head_is_br_if { head } else { chr_region_end(m, ip, limit, head) };
    if head_end < 0 { return false; }
    let head_else = if head_is_br_if { -1 } else { chr_split_if_arms(m, ip, head + 1, head_end) };
    let h_then_s = if head_is_br_if { head } else { head + 1 };
    let h_then_e = if head_is_br_if { head + 1 } else if head_else >= 0 { head_else } else { head_end };
    let h_else_s = if head_is_br_if { head_end } else if head_else >= 0 { head_else + 1 } else { head_end };
    let h_else_e = head_end;

    var is_counted = false;
    var is_direct_limit = false;
    var has_cursor = false;
    var cursor: u32 = 0;
    var cutoff: u32 = 0;
    var counter: u32 = 0;
    var headroom: u32 = 0;
    var cursor_write: i64 = -1;
    var head_cond_start: i64 = -1;
    var cursors: CHrCursor[>..] = [];

    if !head_is_br_if && cmp.kind == CHR_FK_LESS && !cmp.less1.left.is_sub && !cmp.less1.right.is_sub
        && h_else_s == h_else_e && chr_exits_loop(m, ip, h_then_s, h_then_e)
        && cmp.less1.right.sum.n_locals == 1 && cmp.less1.right.sum.extra_max == 0
        && cmp.less1.right.sum.bias >= 1 && cmp.less1.right.sum.bias <= 0x7FFFFFFF {
        let lim = cmp.less1.left.sum;
        let start = cmp.less1.right.sum;
        let cut_l, cut_ok = chr_sum_as_local(lim);
        if !cut_ok { return false; }
        cutoff = cut_l;
        if (cutoff as i64) >= total_locals || !is_i32[cutoff] || write_count[cutoff] != 0 { return false; }
        cursor = start.l0;
        headroom = start.bias;
        if (cursor as i64) >= total_locals || !is_i32[cursor] || write_count[cursor] != 1 || cursor == cutoff {
            return false;
        }
        cursor_write = write_pos[cursor];
        if cursor_write <= head_end { return false; }
        has_cursor = true;
        cursors.push(CHrCursor {
            cursor: cursor,
            cutoff: cutoff,
            headroom: headroom as u64,
            guard_end: head_end,
            first_write: cursor_write,
        });
        if cmp.origin >= 0 && cmp.base_h == 0 && last_effect < cmp.origin {
            head_cond_start = cmp.origin;
        }
    } else if !head_is_br_if && cmp.kind == CHR_FK_GE && !cmp.less1.left.is_sub && !cmp.less1.right.is_sub
        && h_else_s == h_else_e && chr_exits_loop(m, ip, h_then_s, h_then_e) {
        let cnt_l, cnt_ok = chr_sum_as_local(cmp.less1.left.sum);
        let cut_l, cut_ok = chr_sum_as_local(cmp.less1.right.sum);
        if !cnt_ok || !cut_ok { return false; }
        counter = cnt_l;
        cutoff = cut_l;
        if (counter as i64) >= total_locals || !is_i32[counter] || write_count[counter] != 1 || write_pos[counter] <= head_end {
            return false;
        }
        if (cutoff as i64) >= total_locals || !is_i32[cutoff] || write_count[cutoff] != 0 || counter == cutoff {
            return false;
        }
        is_counted = true;
        headroom = 0;
    } else if allow_extended {
        var dl_cur: u32 = 0;
        var dl_cut: u32 = 0;
        var dl_ok = false;
        if head_is_br_if {
            let c0, k0, o0 = chr_match_direct_limit_br_if(cmp);
            dl_cur = c0; dl_cut = k0; dl_ok = o0;
        } else {
            let c0, k0, o0 = chr_match_direct_limit(cmp, m, ip, h_then_s, h_then_e, h_else_s, h_else_e);
            dl_cur = c0; dl_cut = k0; dl_ok = o0;
        }
        if !dl_ok { return false; }
        if (dl_cut as i64) >= total_locals || !is_i32[dl_cut] || write_count[dl_cut] != 0 { return false; }
        if (dl_cur as i64) >= total_locals || !is_i32[dl_cur] || dl_cur == dl_cut { return false; }
        let fw = first_write[dl_cur];
        if fw <= head_end { return false; }
        cursor = dl_cur;
        cutoff = dl_cut;
        is_direct_limit = true;
        has_cursor = true;
        cursors.push(CHrCursor {
            cursor: dl_cur,
            cutoff: dl_cut,
            headroom: 0,
            guard_end: head_end,
            first_write: fw,
        });
    } else {
        return false;
    }

    out.is_counted = is_counted;
    out.is_direct_limit = is_direct_limit;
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
        let lwidth = if allow_extended { chr_load_width(op) } else if op == 0xfd00 { 16 } else { 0 };
        if allow_extended && op == 0x0d && ins.a >= 1 {
            if stack.len == 0 { return false; }
            let cond = stack.pop();
            if is_direct_limit {
                let c2, cut2, ok2 = chr_match_direct_limit_br_if(cond);
                if ok2 && (cut2 as i64) < total_locals && is_i32[cut2] && write_count[cut2] == 0
                    && (c2 as i64) < total_locals && is_i32[c2] && c2 != cut2 && !chr_has_cursor(cursors, c2) {
                    let fw2 = first_write[c2];
                    if fw2 > off {
                        cursors.push(CHrCursor {
                            cursor: c2,
                            cutoff: cut2,
                            headroom: 0,
                            guard_end: off,
                            first_write: fw2,
                        });
                    }
                }
            }
            if cond.kind == CHR_FK_ISZERO && (cond.local as i64) < nonzero.len {
                nonzero[cond.local] = true;
            }
            last_effect = off;
            off += 1;
            continue;
        }
        if op == 2 || op == 3 || op == 4 {
            let rend = chr_region_end(m, ip, limit, off);
            if rend < 0 { return false; }
            if allow_extended && op == 2 && (ins.u64_val as! i64) == -64
                && chr_is_straight_line_block(m, ip, off + 1, rend) {
                let saved_h = stack.len;
                for sub_off in (off + 1)..rend {
                    if !chr_process(stack, lfacts, nonzero, m.insns[ip + sub_off], sub_off, last_effect, allow_extended) {
                        return false;
                    }
                }
                if stack.len != saved_h { return false; }
                off = rend + 1;
                continue;
            }
            var skip_invalidate = false;
            if op == 4 {
                if stack.len == 0 { return false; }
                let cond = stack.pop();
                let b_else = chr_split_if_arms(m, ip, off + 1, rend);
                let bt_s = off + 1;
                let bt_e = if b_else >= 0 { b_else } else { rend };
                let be_s = if b_else >= 0 { b_else + 1 } else { rend };
                let be_e = rend;
                let is_trap = (ins.u64_val as! i64) == -64 && be_s == be_e
                    && bt_e == bt_s + 1 && m.insns[ip + bt_s].opcode == 0;
                if is_trap {
                    var g_at = CHrSum {};
                    let g_len, g_w, g_ok = chr_guarded_access(cond, g_at);
                    if g_ok && (g_len as i64) < total_locals && is_i32[g_len] && write_count[g_len] == 0 {
                        if !has_cursor && is_counted {
                            let cid, cok = chr_pick_cursor(g_at, is_i32, write_count, write_pos, counter, head_end, total_locals);
                            if cok {
                                cursor = cid;
                                cursor_write = write_pos[cid];
                                has_cursor = true;
                                cursors.push(CHrCursor {
                                    cursor: cursor,
                                    cutoff: cutoff,
                                    headroom: 0,
                                    guard_end: head_end,
                                    first_write: cursor_write,
                                });
                            }
                        }
                        var extra = CHrSum {};
                        let r_cut, r_hr, r_ok = chr_resolve_cursor(cursors, g_at, off, total_locals, is_i32, write_count, extra);
                        if r_ok && chr_end_add(out.views, g_len, r_cut, extra, 0, g_w as u64, r_hr, allow_extended) {
                            if cond.origin >= 0 && cond.base_h == stack.len && last_effect < cond.origin {
                                out.guards.push(CHrGuard { start: cond.origin, end: rend, pops_cond: false });
                            } else {
                                out.guards.push(CHrGuard { start: off, end: rend, pops_cond: true });
                            }
                            if allow_extended { skip_invalidate = true; }
                        }
                    }
                } else if allow_extended && (ins.u64_val as! i64) == -64 {
                    if is_direct_limit {
                        let c2, cut2, ok2 = chr_match_direct_limit(cond, m, ip, bt_s, bt_e, be_s, be_e);
                        if ok2 && (cut2 as i64) < total_locals && is_i32[cut2] && write_count[cut2] == 0
                            && (c2 as i64) < total_locals && is_i32[c2] && c2 != cut2 && !chr_has_cursor(cursors, c2) {
                            let fw2 = first_write[c2];
                            if fw2 > rend {
                                cursors.push(CHrCursor {
                                    cursor: c2,
                                    cutoff: cut2,
                                    headroom: 0,
                                    guard_end: rend,
                                    first_write: fw2,
                                });
                            }
                        }
                    }
                    if be_s == be_e && chr_exits_loop(m, ip, bt_s, bt_e) {
                        if cond.kind == CHR_FK_ISZERO && (cond.local as i64) < nonzero.len {
                            nonzero[cond.local] = true;
                        }
                        skip_invalidate = true;
                    } else if bt_s == bt_e && be_s < be_e && chr_exits_loop(m, ip, be_s, be_e) {
                        skip_invalidate = true;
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
            stack.resize(stack.len - a_len, CHrFact {});
            for _ in 0..r_len { stack.push(CHrFact {}); }
            if !skip_invalidate {
                for k in (off + 1)..rend {
                    let ki = m.insns[ip + k];
                    if ki.opcode == 0x21 || ki.opcode == 0x22 {
                        lfacts[ki.a] = CHrFact {};
                        nonzero[ki.a] = false;
                    }
                }
            }
            last_effect = rend;
            off = rend;
        } else if lwidth > 0 {
            if stack.len == 0 { return false; }
            let addr_fact = stack.pop();
            if allow_extended && op == 0x2d {
                stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: 255, .. });
            } else if allow_extended && op == 0x2f {
                stack.push(CHrFact { kind: CHR_FK_BOUNDED, bmax: 65535, .. });
            } else {
                stack.push(CHrFact {});
            }
            last_effect = off;
            let mem = ins.b;
            var addr_sum = CHrSum {};
            let addr_ok = chr_fact_to_sum(addr_fact, addr_sum, allow_extended);
            let ro_cap_ok = (mem as i64) < roles.len && roles[mem] == VIEW_RO
                && (mem as i64) < m.memories.len
                && m.memories[mem].index_type == wtype::IndexType.I32
                && m.memories[mem].limits.max <= 65536;
            if ro_cap_ok && addr_ok && ins.u64_val <= 0xFFFFFFFF {
                if !has_cursor && is_counted {
                    let cid, cok = chr_pick_cursor(addr_sum, is_i32, write_count, write_pos, counter, head_end, total_locals);
                    if cok {
                        cursor = cid;
                        cursor_write = write_pos[cid];
                        has_cursor = true;
                        cursors.push(CHrCursor {
                            cursor: cursor,
                            cutoff: cutoff,
                            headroom: 0,
                            guard_end: head_end,
                            first_write: cursor_write,
                        });
                    }
                }
                var extra0 = CHrSum {};
                let r_cut, r_hr, r_ok = chr_resolve_cursor(cursors, addr_sum, off, total_locals, is_i32, write_count, extra0);
                if r_ok {
                    if !chr_end_add(out.spans, mem, r_cut, extra0, ins.u64_val, lwidth, r_hr, allow_extended) {
                        return false;
                    }
                    var rd_addr = extra0;
                    if !allow_extended {
                        let nb = (extra0.bias as u64) + ins.u64_val;
                        if nb > 0xFFFFFFFF { return false; }
                        rd_addr.bias = nb as! u32;
                    }
                    out.reads.push(CHrRead {
                        offset: off,
                        memory: mem,
                        opcode: op,
                        mem_off: ins.u64_val as! u32,
                        address: rd_addr,
                    });
                }
            }
        } else {
            if !chr_process(stack, lfacts, nonzero, ins, off, last_effect, allow_extended) { return false; }
        }
        off += 1;
    }

    if !has_cursor || out.reads.len == 0 || stack.len != 0 { return false; }
    if !is_direct_limit {
        let upd = lfacts[cursor];
        if upd.kind != CHR_FK_SUM || upd.bound.sum.n_locals != 1 || upd.bound.sum.l0 != cursor || upd.bound.sum.extra_max != 0 {
            return false;
        }
        if upd.bound.sum.bias < 1 || upd.bound.sum.bias > 0x7FFFFFFF { return false; }
        if is_counted {
            if cursor == counter { return false; }
            let cupd = lfacts[counter];
            if cupd.kind != CHR_FK_SUM || cupd.bound.sum.n_locals != 1 || cupd.bound.sum.l0 != counter
                || cupd.bound.sum.extra_max != 0 || cupd.bound.sum.bias != 1 {
                return false;
            }
        }
        out.stride = upd.bound.sum.bias;
    }
    out.cursor = cursor;
    out.valid = true;
    return true;
}

fn chr_find_read(plan: const CHrPlan&, off: i64) -> i64 {
    for i in 0..plan.reads.len {
        if plan.reads[i].offset == off { return i; }
    }
    return -1;
}

fn chr_find_guard(plan: const CHrPlan&, off: i64) -> i64 {
    for i in 0..plan.guards.len {
        if plan.guards[i].start == off { return i; }
    }
    return -1;
}

fn chr_encode_ends(ends: const CHrEnd[:], out: u64[>..]&) {
    out.push(ends.len as u64);
    for e in ends {
        out.push((e.key as u64) | ((e.cutoff as u64) << 32));
        out.push(e.bias);
        out.push(e.n_locals as u64);
        for j in 0..4 {
            out.push((e.locals[j * 2] as u64) | ((e.locals[j * 2 + 1] as u64) << 32));
        }
    }
}

fn chr_precompute_x64_plans(m: const wdec::Module&, out: u64[>..]&) {
    out.clear();
    var roles: u8[>..] = [];
    let ve = library_views(m, roles);
    if !wtype::err_is_ok(ve) || roles.len <= 1 { return; }
    var has_ro = false;
    for i in 1..roles.len { if roles[i] == VIEW_RO { has_ro = true; break; } }
    if !has_ro { return; }
    for bi in 0..m.bodies.len {
        let body = m.bodies[bi];
        let body_end = body.insns_start + body.insns_len;
        for ip in body.insns_start..body_end {
            if m.insns[ip].opcode != 0x03 { continue; }
            var chr = CHrPlan {};
            if !chr_plan_loop(m, bi, ip, roles, chr, true) { continue; }
            if !chr.is_counted && !chr.is_direct_limit && chr.head_cond_start < 0 { continue; }
            var ok = true;
            for vw in chr.views { if vw.bias > 0x100000000 { ok = false; break; } }
            for sp in chr.spans { if sp.bias > 0x100000000 { ok = false; break; } }
            if !ok { continue; }
            let start_pos = out.len;
            out.push(0); // placeholder for next_p
            out.push(bi as u64);
            out.push(ip as u64);
            out.push((if chr.is_counted { 1 as u64 } else { 0 }) | (if chr.is_direct_limit { 2 as u64 } else { 0 }));
            out.push(chr.end as u64);
            out.push(chr.head as u64);
            out.push(chr.head_cond_start as! u64);
            out.push((chr.cursor as u64) | ((chr.cutoff as u64) << 32));
            out.push((chr.counter as u64) | ((chr.headroom as u64) << 32));
            out.push(chr.stride as u64);
            out.push(chr.reads.len as u64);
            for rd in chr.reads {
                out.push(rd.offset as u64);
                out.push(rd.memory as u64);
                out.push((rd.address.bias as u64) | ((rd.address.n_locals as u64) << 32));
                out.push((rd.address.l0 as u64) | ((rd.address.l1 as u64) << 32));
                out.push(rd.address.l2 as u64);
            }
            out.push(chr.guards.len as u64);
            for g in chr.guards {
                out.push(g.start as u64);
                out.push(g.end as u64);
                out.push(if g.pops_cond { 1 } else { 0 });
            }
            chr_encode_ends(chr.views, out);
            chr_encode_ends(chr.spans, out);
            out[start_pos] = out.len as u64;
        }
    }
}
