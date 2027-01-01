namespace waot;

import std;
import aot.x64_ssa;
import aot.x64_ssa_alloc;

// Orders long sums. a + b + c + d is added in the order of the source, so if
// a is the last to be known, everything waits for it and then for three more
// additions. In loops where a depends on the round before, as in hash
// functions, that decides how fast they are. Here the operands that are known
// first are added first. The same goes for exclusive or.

const SUM_PARTS: i64 = 12;     // the most operands of one sum
const SUM_EARLY: i32 = -64;    // when values from outside a loop are known, in cycles from its start

fn ssa_sums_op(op: u16) -> bool { return op == 0x6A || op == 0x7C || op == 0x73 || op == 0x85; }

// About how many cycles a value takes once its operands are known.
fn ssa_latency(op: u16) -> i32 {
    if ssa_loads(op) || op == 0x23 || ssa_lane_loads(op) { return 5; }
    if op == 0x6C || op == 0x7E { return 3; }
    if op >= 0x6D && op <= 0x70 || op >= 0x7F && op <= 0x82 { return 20; }
    if op >= 0x8B && op <= 0xBF && op != 0xA7 && op != 0xAC && op != 0xAD { return 4; }
    if op == SO_CONST || op == SO_PARAM { return 0; }
    return 1;
}

// When v is known for a use in block b.
fn ssa_ready(s: const Ssa&, b: i64, v: i64) -> i32 {
    if v < 0 { return SUM_EARLY; }
    let x = s.values[v];
    if x.op == SO_CONST || x.op == SO_PARAM { return SUM_EARLY; }
    if s.blocks[x.bb].header == s.blocks[b].header { return s.ready[v]; }
    return if s.blocks[x.bb].depth < s.blocks[b].depth { SUM_EARLY } else { 0 };
}

fn ssa_ready_of(s: const Ssa&, b: i64, v: i64) -> i32 {
    let x = s.values[v];
    if x.op == SO_PHI {
        // At the start of a loop, a value from the round before comes the later, the later it was known there.
        let loop_start = s.blocks[b].header == b;
        var last = SUM_EARLY;
        for k in 0..x.b {
            let o = s.args[x.a + k] as i64;
            if o < 0 { continue; }
            let p = s.pred_pool[s.blocks[b].pred + k];
            if loop_start && s.blocks[p].rpo < s.blocks[b].rpo { continue; }
            last = max(last, ssa_ready(s, b, o));
        }
        return last;
    }
    if x.op == SO_CALL || x.op == SO_RESULT { return 0; }
    var ops: i64[3] = [-1; 3];
    var last = SUM_EARLY;
    for k in 0..ssa_operands(s, v, ops) { last = max(last, ssa_ready(s, b, ops[k])); }
    return last + ssa_latency(x.op);
}

fn ssa_order_sums(s: Ssa&) {
    // A sum within a sum is known by the value it belongs to.
    s.ready.clear();
    var any = false;
    var outside = false; // whether there are sums outside of loops
    for b in s.order {
        if !s.blocks[b].reached { continue; }
        let h = s.blocks[b].header;
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let v = s.list[i];
            let x = s.values[v];
            if !ssa_sums_op(x.op) || !x.live { continue; }
            for o in [x.a, x.b] {
                let y = s.values[o];
                if y.op != x.op || y.uses != 1 || y.bb != x.bb { continue; }
                if !any { any = true; s.sum_of.clear(); s.sum_of.resize(s.values.len, -1); }
                s.sum_of[o] = v as! i32;
                if h < 0 { outside = true; } else { s.blocks[h].sums = true; }
            }
        }
    }
    if !any { return; }
    s.ready.resize(s.values.len, 0);
    // The first pass finds how late in a round the values for the next one are known. Times are only compared within
    // the same loop, so the loops without long sums need none.
    for again in 0..2 {
        for b in s.order {
            let h = s.blocks[b].header;
            if !s.blocks[b].reached || !(if h < 0 { outside && again == 1 } else { s.blocks[h].sums }) { continue; }
            var v = s.blocks[b].phis;
            if s.blocks[b].header == b {
                var last = SUM_EARLY;
                if again == 1 {
                    while v >= 0 { if s.values[v].live { last = max(last, ssa_ready_of(s, b, v)); } v = s.values[v].next; }
                }
                s.work.clear();
                v = s.blocks[b].phis;
                while v >= 0 { s.work.push(if again == 1 && s.values[v].live { ssa_ready_of(s, b, v) - last } else { 0 }); v = s.values[v].next; }
                v = s.blocks[b].phis;
                for t in s.work { s.ready[v] = max(t as! i32, SUM_EARLY); v = s.values[v].next; }
            } else { while v >= 0 { if s.values[v].live { s.ready[v] = ssa_ready_of(s, b, v); } v = s.values[v].next; } }
            for i in s.blocks[b].lo..s.blocks[b].hi {
                let v = s.list[i];
                if !s.values[v].live { continue; }
                if again == 1 && ssa_sums_op(s.values[v].op) && s.sum_of[v] < 0 { ssa_order_sum(s, b, v, i); }
                s.ready[v] = ssa_ready_of(s, b, v);
            }
        }
    }
}

// Orders the operands of the sum v, which is at `end` in s.list.
fn ssa_order_sum(s: Ssa&, b: i64, v: i64, end: i64) {
    let op = s.values[v].op;
    var parts: i32[12] = [-1; 12];  // operands
    var inner: i32[12] = [-1; 12];  // the sums within, the last one first
    var n: i64 = 0;
    var m: i64 = 1;
    inner[0] = v as! i32;
    var at: i64 = 0;
    while at < m {
        let x = s.values[inner[at]];
        for o in [x.a, x.b] {
            if s.sum_of[o] == inner[at] {
                if m == SUM_PARTS - 1 { return; }
                inner[m] = o; m += 1;
            } else { if n == SUM_PARTS { return; } parts[n] = o; n += 1; }
        }
        at += 1;
    }
    if m < 2 { return; }
    // The two that are known first are added, and their sum takes their place.
    var times: i32[12] = [0; 12];
    var left: i32[12] = [-1; 12];
    var right: i32[12] = [-1; 12];
    for k in 0..n { times[k] = ssa_ready(s, b, parts[k] as i64); }
    let before = ssa_ready_of(s, b, v);
    var rest = n;
    var made: i64 = 0;
    // A sum takes the place of a value that is made later: -2 - k is the k-th sum.
    while rest > 1 {
        for turn in 0..2 {
            var first = turn;
            for k in turn + 1..rest { if times[k] < times[first] { first = k; } }
            let t = times[first]; let o = parts[first];
            times[first] = times[turn]; parts[first] = parts[turn];
            times[turn] = t; parts[turn] = o;
        }
        left[made] = parts[0]; right[made] = parts[1];
        times[0] = max(times[0], times[1]) + 1;
        parts[0] = (-2 - made) as! i32;
        rest -= 1;
        times[1] = times[rest]; parts[1] = parts[rest];
        made += 1;
    }
    if times[0] >= before { return; }
    // Each sum comes right after the later of its operands.
    var start = end;
    var found: i64 = 1;
    while found < m {
        start -= 1;
        for k in 1..m { if s.list[start] == inner[k] as i64 { found += 1; } }
    }
    var after: i64[12] = [-1; 12];
    for k in 0..made {
        for o in [left[k], right[k]] {
            if o <= -2 { after[k] = max(after[k], after[-2 - o as i64]); continue; }
            for i in start..end { if s.list[i] == o as i64 { after[k] = max(after[k], i); break; } }
        }
        // ssa_lower_call finds the definitions of a call by walking the
        // results immediately after it. Keep them together even if only
        // the first result is needed for this sum.
        while after[k] >= start && after[k] + 1 < end && s.values[s.list[after[k] + 1]].op == SO_RESULT {
            after[k] += 1;
        }
    }
    s.work.clear();
    for i in start - 1..end {
        if i >= start {
            var sum = false;
            for k in 1..m { if s.list[i] == inner[k] as i64 { sum = true; break; } }
            if !sum { s.work.push(s.list[i]); }
        }
        for k in 0..made { if max(after[k], start - 1) == i { s.work.push(inner[made - 1 - k] as i64); } }
    }
    for o, i in s.work { s.list[start + i] = o; }
    for k in 0..made {
        let o = inner[made - 1 - k] as i64;
        let x = if left[k] <= -2 { inner[made + 1 + left[k]] } else { left[k] };
        let y = if right[k] <= -2 { inner[made + 1 + right[k]] } else { right[k] };
        // Instructions take constants on the right.
        let turn = ssa_is_const(s, x);
        s.values[o].a = if turn { y } else { x };
        s.values[o].b = if turn { x } else { y };
        s.values[o].zero = op == 0x6A || op == 0x73 || op == 0x85 && s.values[x].zero && s.values[y].zero;
        s.sum_of[o] = if k == made - 1 { -1 } else { v as! i32 };
        s.ready[o] = ssa_ready_of(s, b, o);
    }
}
