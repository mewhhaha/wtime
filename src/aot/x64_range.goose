namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_tidy;
import aot.x64_fold;
import aot.x64_crc32;

// Check an index range once instead of on every step. For an innermost loop
//     loop  i >= n  br_if out   body   i += step   br 0  end
// whose body is straight-line code, put a copy in front of it:
//     if <there are more than a few rounds>
//         if <every index that i can produce below n passes its checks>
//             loop  body without those checks   i += step   i < n  br_if 0  end
//         end
//     end
// The original loop follows unchanged. After the copy ran it leaves at once,
// and when the test fails it does all the work and traps where it always did.
// Loads and stores keep their own memory checks. In the copy, equal addresses
// apart from a constant share one pointer that advances with i, and values
// that do not change are computed once.

const RANGE_TERMS: i64 = 4;
// Values share their parts, so a walk over them could visit one part many times.
const RANGE_VISITS: i64 = 64;
const RANGE_ROUNDS: u64 = 8;
const RANGE_POINTER: i64 = 100; // edit slots from here on are pointers, below are hoisted values
struct RangeSum { count: i64 = 0, terms: i64[4] = [-1, -1, -1, -1], scales: u64[4] = [0, 0, 0, 0], step: u64 = 0, add: u64 = 0 }
struct RangePart { value: i64 = -1, scale: u64 = 0 }
struct RangeCheck { index: RangeSum = RangeSum {}, limit: RangeSum = RangeSum {}, closed: bool = false, free: bool = false } // free: holds if nothing wraps
struct RangeAdd { at: i64 = 0, add: u64 = 0 }
struct RangeEdit { start: i64 = 0, end: i64 = 0, slot: i64 = -1 } // slot -1 drops a condition
struct RangeEntry { value: i64 = -1, start: i64 = -1, end: i64 = 0, fixed: bool = false, kind: i64 = 0 }
struct RangeHoist { start: i64 = 0, end: i64 = 0, wide: bool = false }
root struct RangePlan {
    counter: i64 = -1,
    step: u64 = 0,
    head: i64 = 0,
    tail: i64 = 0,
    close: i64 = 0,
    index: i64 = -1,
    checks: RangeCheck[>..] = [],
    pointers: RangeSum[>..] = [],
    hoists: RangeHoist[>..] = [],
    edits: RangeEdit[>..] = [],
    adds: RangeAdd[>..] = [],
    stack: RangeEntry[>..] = [],
    written: bool[>..] = [],
}

fn range_op(op: u16) -> wdec::Instruction { return wdec::Instruction { opcode: op, imm_kind: wdec::IMM_NONE, .. }; }
fn range_get(l: i64) -> wdec::Instruction { return wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: l as! u32, .. }; }
fn range_set(l: i64) -> wdec::Instruction { return wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: l as! u32, .. }; }
fn range_const(v: u64) -> wdec::Instruction { return wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: v, .. }; }
fn range_block(op: u16) -> wdec::Instruction { return wdec::Instruction { opcode: op, imm_kind: wdec::IMM_BLOCK, u64_val: (-64 as i64) as! u64, .. }; }

// Write a value as add + step * counter + scale * local + ... over locals that
// the loop does not write.
fn range_sum(t: const FoldState&, p: const RangePlan&, value: i64, out: RangeSum&) -> bool {
    var parts: RangePart[RANGE_VISITS] = [RangePart {}; RANGE_VISITS];
    parts[0] = RangePart { value: value, scale: 1 };
    var count: i64 = 1;
    for _ in 0..RANGE_VISITS - 1 {
        if count == 0 { return true; }
        count -= 1;
        let v = parts[count].value;
        let scale = parts[count].scale;
        let x = t.values[v];
        if x.op == FOLD_CONST { out.add += x.imm * scale; }
        else if x.op == FOLD_OFFSET {
            out.add += x.imm * scale;
            parts[count] = RangePart { value: x.a, scale: scale };
            count += 1;
        } else if v == p.index { out.step += scale; }
        else if x.holder >= 0 && t.locals[x.holder] == v && !p.written[x.holder] {
            var slot: i64 = 0;
            while slot < out.count && out.terms[slot] != x.holder { slot += 1; }
            if slot == RANGE_TERMS { return false; }
            if slot == out.count { out.terms[slot] = x.holder; out.count += 1; }
            out.scales[slot] += scale;
        } else if x.op == FOLD_SCALE {
            if x.imm > 0xFFFF || scale > 0xFFFF { return false; }
            parts[count] = RangePart { value: x.a, scale: scale * x.imm };
            count += 1;
        } else if x.op == 0x7C {
            parts[count] = RangePart { value: x.b, scale: scale };
            parts[count + 1] = RangePart { value: x.a, scale: scale };
            count += 2;
        } else { return false; }
    }
    return count == 0;
}
// Small enough that a sum below 2^60 cannot wrap once the terms are bounded.
fn range_is_small(s: const RangeSum&) -> bool {
    if s.add > 0x3FFFFFFF || s.step > 0xFFFF { return false; }
    for k in 0..s.count { if s.scales[k] > 0xFFFF { return false; } }
    return true;
}
fn range_same_base(a: const RangeSum&, b: const RangeSum&) -> bool {
    if a.count != b.count || a.step != b.step { return false; }
    for k in 0..a.count { if a.terms[k] != b.terms[k] || a.scales[k] != b.scales[k] { return false; } }
    return true;
}
// Collect the comparisons that make a trap condition true.
fn range_condition(t: const FoldState&, p: RangePlan&, value: i64) -> bool {
    var parts: i64[RANGE_VISITS] = [0; RANGE_VISITS];
    parts[0] = value;
    var count: i64 = 1;
    for _ in 0..RANGE_VISITS - 1 {
        if count == 0 { return true; }
        count -= 1;
        let x = t.values[parts[count]];
        if x.op == 0x72 {
            parts[count] = x.b;
            parts[count + 1] = x.a;
            count += 2;
        } else if !range_compare(t, p, x) { return false; }
    }
    return count == 0;
}
fn range_compare(t: const FoldState&, p: RangePlan&, x: const FoldValue&) -> bool {
    var index = x.a;
    var limit = x.b;
    if x.op == 0x54 || x.op == 0x58 { index = x.b; limit = x.a; }
    else if x.op != 0x5A && x.op != 0x56 { return false; }
    var c = RangeCheck { closed: x.op == 0x56 || x.op == 0x54, .. };
    if !range_sum(t, p, index, c.index) || !range_sum(t, p, limit, c.limit) { return false; }
    if !range_is_small(c.index) { return false; }
    if range_is_small(c.limit) && range_same_base(c.index, c.limit) && (c.limit.add > c.index.add || c.closed && c.limit.add == c.index.add) { c.free = true; }
    else if c.limit.step != 0 { return false; }
    for k in 0..p.checks.len {
        let o = p.checks[k];
        if !o.free && !c.free && o.closed == c.closed && o.limit.add == c.limit.add && range_same_base(o.limit, c.limit) && range_same_base(o.index, c.index) {
            if c.index.add > o.index.add { p.checks[k].index.add = c.index.add; }
            return true;
        }
    }
    if p.checks.len == 8 { return false; }
    p.checks.push(c);
    return true;
}
fn range_take(t: FoldState&, p: RangePlan&, consumer: bool) -> RangeEntry {
    var e = if p.stack.len == 0 { RangeEntry { value: fold_fresh(t), .. } } else { p.stack.pop() };
    // An unchanging computation that something else uses.
    if consumer && e.fixed && e.start >= 0 && e.end - e.start >= 2 && e.kind != 0 && p.hoists.len < 6 {
        p.edits.push(RangeEdit { start: e.start, end: e.end, slot: p.hoists.len });
        p.hoists.push(RangeHoist { start: e.start, end: e.end, wide: e.kind == 64 });
    }
    return e;
}

// Fill the plan for the loop at `ip`. False if it has another shape.
fn range_match(m: const wdec::Module&, ip: i64, end: i64, locals: i64, t: FoldState&, p: RangePlan&) -> bool {
    if m.insns[ip].imm_kind != wdec::IMM_BLOCK || (m.insns[ip].u64_val as! i64) != -64 || ip + 12 >= end { return false; }
    let bound = m.insns[ip + 2];
    if m.insns[ip + 1].opcode != 0x20 || bound.opcode != 0x20 && bound.opcode != 0x42 || m.insns[ip + 3].opcode != 0x59
        || m.insns[ip + 4].opcode != 0x0D || m.insns[ip + 4].a == 0 { return false; }
    if bound.opcode == 0x42 && (bound.u64_val < 8 || bound.u64_val > 0x7FFFFFFF) { return false; }
    p.counter = m.insns[ip + 1].a as i64;
    p.head = ip + 5;
    p.written.clear(); p.written.resize(locals, false);
    var at = p.head;
    while at < end && at < ip + 600 {
        let op = m.insns[at].opcode;
        if op == 0x0B { break; }
        if op == 0x04 {
            let trap = fold_trap_length(m, at, end);
            if trap == 0 { return false; }
            at += trap;
            continue;
        }
        if op == 0x21 || op == 0x22 { p.written[m.insns[at].a] = true; }
        else if op == 0x0C { break; }
        else if op < 0x20 && op != 0x01 && op != 0x1A && op != 0x1B || op == 0x24 || op == 0x25 || op == 0x26 || op >= 0xFB00 && op < 0xFD00
            || op >= 0xFE00 || op == 0x40 || op >= 0xD0 && op <= 0xEF { return false; }
        at += 1;
    }
    if at + 1 >= end || m.insns[at].opcode != 0x0C || m.insns[at].a != 0 || m.insns[at + 1].opcode != 0x0B || at - p.head < 6 { return false; }
    p.close = at + 1;
    p.tail = at - 4;
    let step = m.insns[p.tail + 1];
    if m.insns[p.tail].opcode != 0x20 || step.opcode != 0x42 || m.insns[p.tail + 2].opcode != 0x7C || m.insns[p.tail + 3].opcode != 0x21
        || (m.insns[p.tail].a as i64) != p.counter || (m.insns[p.tail + 3].a as i64) != p.counter
        || step.u64_val == 0 || step.u64_val > 0xFFFF { return false; }
    p.step = step.u64_val;
    for k in p.head..p.tail { if (m.insns[k].opcode == 0x21 || m.insns[k].opcode == 0x22) && (m.insns[k].a as i64) == p.counter { return false; } }
    if bound.opcode == 0x20 && ((bound.a as i64) == p.counter || p.written[bound.a]) { return false; }

    t.values.clear(); t.locals.clear(); t.facts.clear();
    t.heads.clear(); t.heads.resize(1024, -1);
    p.checks.clear(); p.pointers.clear(); p.hoists.clear(); p.edits.clear(); p.adds.clear(); p.stack.clear();
    for l in 0..locals {
        let v = fold_fresh(t);
        t.values[v].holder = l as! i32;
        t.locals.push(v);
    }
    p.index = t.locals[p.counter];
    at = p.head;
    while at < p.tail {
        let ins = m.insns[at];
        let op = ins.opcode;
        if op == 0x20 {
            p.stack.push(RangeEntry { value: t.locals[ins.a], start: at, end: at + 1, fixed: !p.written[ins.a] });
        } else if op == 0x41 || op == 0x42 {
            p.stack.push(RangeEntry { value: fold_const(t, if op == 0x41 { (ins.a as u64) } else { ins.u64_val }), start: at, end: at + 1, fixed: true });
        } else if op == 0x21 || op == 0x22 {
            let e = range_take(t, p, true);
            t.locals[ins.a] = e.value;
            if op == 0x22 { p.stack.push(RangeEntry { value: e.value, .. }); }
        } else if tidy_pure_push(op) {
            p.stack.push(RangeEntry { value: fold_fresh(t), start: at, end: at + 1 });
        } else if tidy_pure_unary(op, false) {
            let keep = p.stack.len > 0 && p.stack[p.stack.len - 1].fixed;
            let e = range_take(t, p, !keep);
            p.stack.push(RangeEntry { value: fold_unary(t, op, ins.a as u64, e.value), start: if e.end == at { e.start } else { -1 }, end: at + 1, fixed: keep, kind: fold_kind(op) });
        } else if tidy_pure_binary(op) {
            let n = p.stack.len;
            let keep = n > 1 && p.stack[n - 1].fixed && p.stack[n - 2].fixed;
            let r = range_take(t, p, !keep);
            let l = range_take(t, p, !keep);
            let joined = r.start >= 0 && r.end == at && l.end == r.start;
            p.stack.push(RangeEntry { value: fold_binary(t, op, ins.a as u64, l.value, r.value), start: if joined { l.start } else { -1 }, end: at + 1,
                fixed: keep && joined, kind: fold_kind(op) });
        } else if op >= 0x28 && op <= 0x35 || op >= 0x36 && op <= 0x3E {
            if op >= 0x36 { let _ = range_take(t, p, true); }
            let fixed = p.stack.len > 0 && p.stack[p.stack.len - 1].fixed;
            let e = range_take(t, p, fixed);
            var s = RangeSum {};
            if ins.b == 0 && e.start >= 0 && range_sum(t, p, e.value, s) && s.step > 0 && range_is_small(s) && ins.u64_val < 0x3FFFFFFF {
                var slot: i64 = -1;
                for k in 0..p.pointers.len { if range_same_base(p.pointers[k], s) { slot = k; } }
                if slot < 0 && p.pointers.len < 4 { slot = p.pointers.len; p.pointers.push(s); p.pointers[slot].add = 0; }
                if slot >= 0 {
                    p.adds.push(RangeAdd { at: at, add: s.add });
                    p.edits.push(RangeEdit { start: e.start, end: e.end, slot: RANGE_POINTER + slot });
                }
            }
            if op <= 0x35 { p.stack.push(RangeEntry { value: fold_fresh(t), .. }); }
        } else if op == 0x04 {
            let e = range_take(t, p, false);
            let before = p.checks.len;
            let trap = fold_trap_length(m, at, end);
            if range_condition(t, p, e.value) { p.edits.push(RangeEdit { start: at, end: at + trap }); }
            else { while p.checks.len > before { let _ = p.checks.pop(); } }
            at += trap;
            continue;
        } else if op == 0x1A { let _ = range_take(t, p, true); }
        else if op == 0x1B {
            for _ in 0..3 { let _ = range_take(t, p, true); }
            p.stack.push(RangeEntry { value: fold_fresh(t), .. });
        } else if op == 0x01 {}
        else { p.stack.clear(); }
        at += 1;
    }
    return p.checks.len > 0;
}

// Push sum + scale * local ..., with the counter at its last value or as it is.
fn range_emit_sum(out: wdec::Instruction[>..]&, s: const RangeSum&, last: i64, counter: i64) {
    out.push(range_const(s.add));
    for k in 0..s.count {
        out.push(range_get(s.terms[k]));
        if s.scales[k] != 1 { out.push(range_const(s.scales[k])); out.push(range_op(0x7E)); }
        out.push(range_op(0x7C));
    }
    if s.step != 0 {
        out.push(range_get(if last >= 0 { last } else { counter }));
        if s.step != 1 { out.push(range_const(s.step)); out.push(range_op(0x7E)); }
        out.push(range_op(0x7C));
    }
}
fn range_emit_and(out: wdec::Instruction[>..]&, first: bool&) {
    if !first { out.push(range_op(0x71)); }
    first = false;
}
fn range_emit_terms(out: wdec::Instruction[>..]&, s: const RangeSum&, seen: bool[>..]&, first: bool&) {
    for k in 0..s.count {
        if seen[s.terms[k]] { continue; }
        seen[s.terms[k]] = true;
        out.push(range_get(s.terms[k])); out.push(range_const(1 << 40)); out.push(range_op(0x58));
        range_emit_and(out, first);
    }
}
fn range_edit_at(p: const RangePlan&, ip: i64) -> i64 {
    var best: i64 = -1;
    for k in 0..p.edits.len { if p.edits[k].start == ip && (best < 0 || p.edits[k].end > p.edits[best].end) { best = k; } }
    return best;
}
// Emit the guarded copy. New locals: the last index, the hoisted values, the pointers.
fn range_emit(m: const wdec::Module&, ip: i64, p: const RangePlan&, base: i64, locals: i64, out: wdec::Instruction[>..]&) {
    let bound = m.insns[ip + 2];
    let last = base;
    let hoisted = base + 1;
    let pointers = hoisted + p.hoists.len;
    var seen: bool[>..] = [];
    seen.resize(locals, false);
    var first = true;
    // A few rounds take less time than the test does.
    let gate = bound.opcode == 0x20;
    if gate {
        out.push(range_get(p.counter)); out.push(range_const(p.step * RANGE_ROUNDS)); out.push(range_op(0x7C));
        out.push(bound); out.push(range_op(0x53)); out.push(range_block(0x04));
    }
    out.push(range_get(p.counter)); out.push(bound); out.push(range_op(0x54)); // from zero on
    range_emit_and(out, first);
    if bound.opcode == 0x20 {
        out.push(bound); out.push(range_const(0x7FFFFFFF)); out.push(range_op(0x58));
        range_emit_and(out, first);
        out.push(bound); out.push(range_const(1)); out.push(range_op(0x7D)); out.push(range_set(last));
    } else { out.push(range_const(bound.u64_val - 1)); out.push(range_set(last)); }
    for c in p.checks {
        range_emit_terms(out, c.index, seen, first);
        if c.free { continue; }
        range_emit_sum(out, c.index, last, p.counter);
        range_emit_sum(out, c.limit, last, p.counter);
        out.push(range_op(if c.closed { 0x58 } else { 0x54 }));
        range_emit_and(out, first);
    }
    for s in p.pointers { range_emit_terms(out, s, seen, first); }
    out.push(range_block(0x04));
    for h, k in p.hoists {
        for at in h.start..h.end { out.push(m.insns[at]); }
        out.push(range_set(hoisted + k));
    }
    for s, k in p.pointers { range_emit_sum(out, s, -1, p.counter); out.push(range_set(pointers + k)); }
    out.push(range_block(0x03));
    var at = p.head;
    while at < p.tail {
        let e = range_edit_at(p, at);
        if e >= 0 {
            let edit = p.edits[e];
            if edit.slot < 0 { out.push(range_op(0x1A)); }
            else { out.push(range_get(if edit.slot >= RANGE_POINTER { pointers + edit.slot - RANGE_POINTER } else { hoisted + edit.slot })); }
            at = edit.end;
            continue;
        }
        out.push(m.insns[at]);
        for d in p.adds { if d.at == at { out[out.len - 1].u64_val += d.add; } }
        at += 1;
    }
    for s, k in p.pointers {
        out.push(range_get(pointers + k)); out.push(range_const(s.step * p.step)); out.push(range_op(0x7C)); out.push(range_set(pointers + k));
    }
    for at in p.tail..p.tail + 4 { out.push(m.insns[at]); }
    out.push(range_get(p.counter)); out.push(bound); out.push(range_op(0x53));
    var again = range_op(0x0D);
    again.imm_kind = wdec::IMM_INDEX;
    out.push(again);
    out.push(range_op(0x0B));
    out.push(range_op(0x0B));
    if gate { out.push(range_op(0x0B)); }
}

fn x64_range_body(m: wdec::Module&, bi: i64, t: FoldState&, out: wdec::Instruction[>..]&) -> bool {
    let body = m.bodies[bi];
    let params = m.subtypes[m.functions[bi]].len1;
    let start = body.insns_start;
    let end = start + body.insns_len;
    if body.insns_len < 20 || params + body.locals_len > 5000 || body.insns_len > 200000 { return false; }
    var loops = false;
    for ip in start..end { if m.insns[ip].opcode == 0x03 { loops = true; break; } }
    if !loops { return false; }
    var p = RangePlan {};
    var added: i64 = 0;
    var kinds: wtype::ValType[>..] = [];
    out.clear();
    var from = start;
    for ip in start..end {
        if m.insns[ip].opcode != 0x03 || kinds.len > 60 || added > body.insns_len + 200 { continue; }
        if x64_is_crc32_loop(m, bi, ip) || !range_match(m, ip, end, params + body.locals_len, t, p) { continue; }
        for k in from..ip { out.push(m.insns[k]); }
        from = ip;
        let before = out.len;
        range_emit(m, ip, p, params + body.locals_len + kinds.len, params + body.locals_len, out);
        added += out.len - before;
        kinds.push(wtype::vt_i64());
        for h in p.hoists { kinds.push(if h.wide { wtype::vt_i64() } else { wtype::ValType { kind: wtype::ValKind.I32, .. } }); }
        for _ in p.pointers { kinds.push(wtype::vt_i64()); }
    }
    if added == 0 { return false; }
    for k in from..end { out.push(m.insns[k]); }
    let first = m.local_types.len;
    for l in 0..body.locals_len { m.local_types.push(m.local_types[body.locals_start + l]); }
    for k in kinds { m.local_types.push(k); }
    m.bodies[bi].locals_start = first;
    m.bodies[bi].locals_len = body.locals_len + kinds.len;
    m.bodies[bi].maximum_nesting += 3;
    m.bodies[bi].stack_peak += 4;
    m.bodies[bi].insns_start = m.insns.len;
    m.bodies[bi].insns_len = out.len;
    m.insns.append(out);
    return true;
}
