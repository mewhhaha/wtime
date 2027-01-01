namespace waot;

import std;
import aot.x64_ssa;
import aot.x64_ssa_alloc;

// Goose passes a part of an array as one vector of two numbers: where it starts and how long it is. A loop over it asks for
// both in every round, and taking a number out of a vector register costs more than reading it from the stack. Here the
// halves of such a vector become values of their own: what was put in, a load of eight bytes, or a number that is taken out
// once, where the vector comes from. A vector that passes through phis does so in halves if all its sources are like that.

const VIEW_TAKE: u16 = 0xFD1D;    // i64x2.extract_lane
const VIEW_PUT: u16 = 0xFD1E;     // i64x2.replace_lane
const VIEW_SPLAT: u16 = 0xFD12;   // i64x2.splat
const VIEW_LOAD: u16 = 0xFD00;    // v128.load
const VIEW_ROUNDS: i64 = 40;

root struct SsaViews {
    half: i32[>..] = [],    // the two halves of each value, or -1
    first: i32[>..] = [],   // the first value that goes after this one, or -1
    next: i32[>..] = [],
    good: i8[>..] = [],     // of a phi of vectors, -1 if its halves are not worth having
    phis: i64[>..] = [],    // new phis whose arguments are missing, with the old phi and the half
}

// The vector below what was put into half k on top of it, or the number itself.
fn view_strip(s: const Ssa&, v: i64, k: u64) -> i64, bool {
    var x = ssa_find(s, v);
    while true {
        let y = s.values[x];
        if y.op == VIEW_SPLAT { return ssa_find(s, y.a), true; }
        if y.op != VIEW_PUT { return x, false; }
        if y.imm == k { return ssa_find(s, y.b), true; }
        x = ssa_find(s, y.a);
    }
}

// Whether the halves of a vector are at hand where it is made.
fn view_source(s: const Ssa&, x: const SsaValue&) -> bool {
    return x.op == SO_PARAM || x.op == SO_RESULT || x.op == SO_CONST || x.op == VIEW_LOAD && ssa_reaches_on(s, x.b, 8);
}

// Finds the phis whose sources all are like that. Assumes the best of phis until no answer changes. False if that takes too long.
fn view_judge(s: const Ssa&, w: SsaViews&) -> bool {
    var changed = true;
    var round: i64 = 0;
    while changed {
        round += 1;
        if round > VIEW_ROUNDS { return false; }
        changed = false;
        for b in s.order {
            var phi = s.blocks[b].phis;
            while phi >= 0 {
                let x = s.values[phi];
                if x.ty == ST_V128 && x.live && x.same < 0 && w.good[phi] == 0 {
                    for j in 0..x.b {
                        let arg = s.args[x.a + j];
                        if arg < 0 { continue; }
                        for k in 0..2 {
                            let o, number = view_strip(s, arg, k as u64);
                            if number { continue; }
                            if !view_source(s, s.values[o]) && (s.values[o].op != SO_PHI || w.good[o] != 0) { w.good[phi] = -1; }
                        }
                    }
                    if w.good[phi] != 0 { changed = true; }
                }
                phi = x.next;
            }
        }
    }
    return true;
}

fn view_after(s: Ssa&, w: SsaViews&, x: i64, v: SsaValue) -> i64 {
    let id = s.values.len;
    s.values.push(v);
    s.values[id].bb = s.values[x].bb;
    w.next.push(w.first[x]);
    w.first[x] = id as! i32;
    return id;
}

// Half k of a vector as a number, or -1 if it has to be taken out where it is needed.
fn view_half(s: Ssa&, w: SsaViews&, v: i64, k: i64) -> i64 {
    let x, number = view_strip(s, v, k as! u64);
    if number { return x; }
    let y = s.values[x];
    if y.op == SO_CONST { return ssa_const(s, if k == 0 { y.imm } else { s.wides[y.b] }); }
    if x >= w.good.len { return -1; }
    if w.half[x * 2 + k] >= 0 { return w.half[x * 2 + k]; }
    var half: i64 = -1;
    if y.op == SO_PHI && w.good[x] == 0 {
        half = s.values.len;
        let args = s.args.len;
        for _ in 0..y.b { s.args.push(-1); }
        s.values.push(SsaValue { op: SO_PHI, a: args as! i32, b: y.b, bb: y.bb, next: s.blocks[y.bb].phis as! i32, .. });
        s.blocks[y.bb].phis = half;
        w.next.push(-1);
        w.phis.push(half);
        w.phis.push(x);
        w.phis.push(k);
    } else if !view_source(s, y) { return -1; } else if y.op == VIEW_LOAD {
        half = view_after(s, w, x, SsaValue { op: 0x29, scale: y.scale, a: y.a, b: y.b + (k * 8) as! i32, stamp: y.stamp, .. });
    } else {
        half = view_after(s, w, x, SsaValue { op: VIEW_TAKE, a: x as! i32, imm: k as! u64, .. });
    }
    w.half[x * 2 + k] = half as! i32;
    return half;
}

fn ssa_views(s: Ssa&) {
    var any = false;
    for v in s.list { if s.values[v].op == VIEW_TAKE && s.values[v].live { any = true; break; } }
    if !any { return; }
    var w = SsaViews {};
    let count = s.values.len;
    w.half.resize(count * 2, -1);
    w.first.resize(count, -1);
    w.next.resize(count, -1);
    w.good.resize(count, 0);
    if !view_judge(s, w) { return; }
    any = false;
    for v in s.list {
        let x = s.values[v];
        if x.op != VIEW_TAKE || !x.live || x.same >= 0 { continue; }
        let half = view_half(s, w, x.a, x.imm as! i64);
        while w.next.len < s.values.len { w.next.push(-1); w.first.push(-1); }
        if half >= 0 { s.values[v].same = half as! i32; any = true; }
    }
    if !any { return; }
    var i: i64 = 0;
    while i < w.phis.len {
        let phi = w.phis[i];
        let old = s.values[w.phis[i + 1]];
        let k = w.phis[i + 2];
        i += 3;
        for j in 0..old.b {
            let arg = s.args[old.a + j];
            if arg < 0 { continue; }
            let half = view_half(s, w, arg, k);
            while w.next.len < s.values.len { w.next.push(-1); w.first.push(-1); }
            if half < 0 { s.failed = true; return; }
            s.args[s.values[phi].a + j] = half;
        }
    }
    // Often only the start of a view changes in a loop.
    var changed = true;
    while changed {
        changed = false;
        i = 0;
        while i < w.phis.len {
            let phi = w.phis[i];
            i += 3;
            if s.values[phi].same >= 0 { continue; }
            let one = ssa_phi_value(s, phi);
            if one >= 0 { s.values[phi].same = one as! i32; changed = true; }
        }
    }
    // Puts the new values after the vectors they come from, but not between the results of one call.
    s.work.clear();
    s.work.append(s.list);
    s.list.clear();
    for b in s.order {
        let lo = s.blocks[b].lo;
        let hi = s.blocks[b].hi;
        s.blocks[b].lo = s.list.len;
        var from = lo;
        for at in lo..hi {
            let o = s.work[at];
            s.list.push(o);
            if at + 1 < hi { let op = s.values[s.work[at + 1]].op; if op == SO_PARAM || op == SO_RESULT { continue; } }
            for p in from..at + 1 {
                var n = w.first[s.work[p]];
                while n >= 0 { s.list.push(n); n = w.next[n]; }
            }
            from = at + 1;
        }
        s.blocks[b].hi = s.list.len;
    }
    for v in 0..s.values.len { s.values[v].live = false; s.values[v].uses = 0; s.values[v].hint = -1; }
    ssa_mark(s);
}
