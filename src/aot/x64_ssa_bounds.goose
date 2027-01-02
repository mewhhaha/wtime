namespace waot;

import std;
import decode.module;
import aot.x64_asm;
import aot.x64_ssa;

// What is known about the size of whole numbers, to leave out comparisons and memory checks that cannot fail.
// The facts are constants and masks, how a loop counts, and the branches that lead to a place.

// A signed number of 64 bits is from lo to hi. The ends of the type mean that nothing is known.
struct SsaBounds { lo: i64 = SSA_LOWEST, hi: i64 = SSA_HIGHEST }

const SSA_LOWEST: i64 = -9223372036854775807 - 1;
const SSA_HIGHEST: i64 = 9223372036854775807;
const SSA_LARGE: i64 = 1 << 61; // bounds beyond this are not kept, so that sums of two cannot overflow
const SSA_BOUND_STEPS: i64 = 200;

fn ssa_bounds(lo: i64, hi: i64) -> SsaBounds {
    return SsaBounds { lo: if lo < -SSA_LARGE { SSA_LOWEST } else { min(lo, SSA_LARGE) }, hi: if hi > SSA_LARGE { SSA_HIGHEST } else { max(hi, -SSA_LARGE) } };
}

inline fn ssa_bounded(x: SsaBounds) -> bool { return x.lo != SSA_LOWEST && x.hi != SSA_HIGHEST; }

// Nothing is known about a sum that can pass an end of the type.
fn ssa_sum(x: SsaBounds, y: SsaBounds) -> SsaBounds {
    if x.hi == SSA_HIGHEST && y.hi > 0 || y.hi == SSA_HIGHEST && x.hi > 0 || x.lo == SSA_LOWEST && y.lo < 0 || y.lo == SSA_LOWEST && x.lo < 0 { return SsaBounds {}; }
    return ssa_bounds(if x.lo == SSA_LOWEST || y.lo == SSA_LOWEST { SSA_LOWEST } else { x.lo + y.lo },
        if x.hi == SSA_HIGHEST || y.hi == SSA_HIGHEST { SSA_HIGHEST } else { x.hi + y.hi });
}

// What a value of a comparison with c tells about x.
fn ssa_narrow(x: SsaBounds, op: u16, holds: bool, n: u64) -> SsaBounds {
    let w32 = op < 0x51;
    var k = (if holds { op } else { ssa_opposite(op) }) - (if w32 { 0x46 } else { 0x51 });
    // A comparison of the lower halves tells about the numbers if both are below 2^31, or 2^32 without signs.
    if w32 && (x.lo < 0 || x.hi > (if k == 2 || k == 4 || k == 6 || k == 8 { 0x7FFFFFFF } else { 0xFFFFFFFF })) { return x; }
    let c = if w32 && !(k == 2 || k == 4 || k == 6 || k == 8) { (n & 0xFFFFFFFF) as! i64 } else { ssa_signed(w32, n) };
    if c < -SSA_LARGE || c > SSA_LARGE { return x; }
    if k == 0 { return SsaBounds { lo: c, hi: c }; }
    var lo = x.lo;
    var hi = x.hi;
    if k == 1 {
        if c == 0 && lo == 0 && hi >= 1 { lo = 1; }
        else { return x; }
        return ssa_bounds(lo, hi);
    }
    if k == 3 || k == 7 {
        // Below a number that is not negative without signs: not negative either.
        if c < 0 { return x; }
        lo = max(lo, 0);
        k -= 1;
        if k == 2 { hi = min(hi, c - 1); } else { hi = min(hi, c); }
    } else if k == 2 { hi = min(hi, c - 1); }
    else if k == 6 { hi = min(hi, c); }
    else if k == 4 || k == 5 && lo >= 0 && c >= 0 { lo = max(lo, c + 1); }
    else if k == 8 || k == 9 && lo >= 0 && c >= 0 { lo = max(lo, c); }
    // Only code that never runs has nothing in between.
    if lo > hi { return x; }
    return ssa_bounds(lo, hi);
}

// Uses the branches that lead to the start of a block.
fn ssa_guards(s: Ssa&, b: i64, v: i64, known: SsaBounds) -> SsaBounds {
    var x = known;
    var at = s.blocks[b].gate;
    while at != 0 && s.tries > 0 {
        s.tries -= 1;
        let p = s.blocks[at].only;
        if s.blocks[p].term == SO_BRANCH {
            let holds = s.blocks[p].s0 == at;
            var c = s.blocks[p].cond;
            // All parts of what `or` joins are zero if the whole is, and none of what `and` joins if the whole is not.
            let joins: u16 = if holds { 0x71 } else { 0x72 };
            for _ in 0..8 {
                let w = s.values[c];
                if w.op == joins { x = ssa_guard(s, w.a, holds, v, x); c = w.b; } else { break; }
            }
            x = ssa_guard(s, c, holds, v, x);
        }
        at = s.blocks[p].gate;
    }
    return x;
}

inline fn ssa_guard(s: const Ssa&, c: i64, holds: bool, v: i64, x: SsaBounds) -> SsaBounds {
    if c == v && x.lo >= 0 && x.hi <= 0xFFFFFFFF {
        if !holds { return SsaBounds { lo: 0, hi: 0 }; }
        if x.lo == 0 && x.hi >= 1 { return SsaBounds { lo: 1, hi: x.hi }; }
        return x;
    }
    let w = s.values[c];
    if w.op < 0x46 || w.op > 0x5A || w.op == 0x50 { return x; }
    if w.a == v as! i32 && ssa_is_const(s, w.b) {
        return ssa_narrow(x, w.op, holds, s.values[w.b].imm);
    }
    // Unsigned strict comparison `u <_u v` or `v >_u u` proves `v >= 1`.
    let eff = if holds { w.op } else { ssa_opposite(w.op) };
    if x.lo == 0 && x.hi >= 1 {
        if (w.b == v as! i32 && (eff == 0x49 || eff == 0x54)) || (w.a == v as! i32 && (eff == 0x4B || eff == 0x56)) {
            return SsaBounds { lo: 1, hi: x.hi };
        }
    }
    return x;
}

recursive fn ssa_known(s: Ssa&, b: i64, v: i64, depth: i64) -> SsaBounds {
    let x = s.values[v];
    if x.op == SO_CONST { return ssa_bounds(x.imm as! i64, x.imm as! i64); }
    if x.ty != ST_INT { return SsaBounds {}; }
    var r = SsaBounds {};
    if x.zero { r = SsaBounds { lo: 0, hi: 0xFFFFFFFF }; }
    if ssa_compares(x.op) { return SsaBounds { lo: 0, hi: 1 }; }
    if x.op == 0x2D || x.op == 0x31 { r.hi = 255; }
    else if x.op == 0x2F || x.op == 0x33 { r = SsaBounds { lo: 0, hi: 65535 }; }
    else if x.op == 0x30 { r = SsaBounds { lo: -128, hi: 127 }; }
    else if x.op == 0x32 { r = SsaBounds { lo: -32768, hi: 32767 }; }
    else if x.op == 0xAC {
        r = SsaBounds { lo: -2147483648, hi: 2147483647 };
        if depth > 0 && s.tries > 0 {
            s.tries -= 1;
            let p = ssa_known(s, b, x.a, depth - 1);
            if p.lo >= 0 && p.hi <= 0x7FFFFFFF { r = p; }
        }
    } else if x.op == 0xA7 {
        if depth > 0 && s.tries > 0 {
            s.tries -= 1;
            let p = ssa_known(s, b, x.a, depth - 1);
            if p.lo >= 0 && p.hi <= 0xFFFFFFFF { r = p; }
        }
    }
    if x.op == 0x31 { r.lo = 0; }
    if x.op == SO_PHI {
        if x.c >= 0 { let y = s.bounds[x.c]; r = SsaBounds { lo: max(r.lo, y.lo), hi: min(r.hi, y.hi) }; }
    } else if depth > 0 && s.tries > 0 && (x.op >= 0x6A && x.op <= 0x76 || x.op >= 0x7C && x.op <= 0x88) && ssa_is_const(s, x.b) {
        s.tries -= 1;
        let w32 = x.op <= 0x76;
        let k = x.op - (if w32 { 0x6A } else { 0x7C });
        let c = s.values[x.b].imm;
        var p = SsaBounds {};
        if k == 0 || k == 7 || k == 10 || k == 12 { p = ssa_known(s, b, x.a, depth - 1); }
        // The operation only takes the lower half.
        if w32 && (p.lo < 0 || p.hi > 0xFFFFFFFF) { p = SsaBounds { lo: 0, hi: 0xFFFFFFFF }; }
        if k == 0 {
            var y = ssa_sum(p, ssa_bounds(if w32 { (c & 0xFFFFFFFF) as! i64 } else { c as! i64 }, if w32 { (c & 0xFFFFFFFF) as! i64 } else { c as! i64 }));
            if w32 {
                if y.lo > 0xFFFFFFFF { y = SsaBounds { lo: y.lo - 4294967296, hi: y.hi - 4294967296 }; }
                if y.lo >= 0 && y.hi <= 0xFFFFFFFF { r = y; }
            } else { r = SsaBounds { lo: max(r.lo, y.lo), hi: min(r.hi, y.hi) }; }
        } else if k == 7 && c < 1 << 61 {
            r = SsaBounds { lo: 0, hi: if p.lo >= 0 { min(p.hi, c as! i64) } else { c as! i64 } };
        } else if k == 12 {
            let n = (c & (if w32 { 31 } else { 63 })) as! u32;
            if p.lo >= 0 && p.hi != SSA_HIGHEST { r = SsaBounds { lo: p.lo >> n, hi: p.hi >> n }; }
            else if n >= 3 { r = SsaBounds { lo: 0, hi: (1 as i64) << (64 - n) }; }
        } else if k == 10 {
            let n = (c & (if w32 { 31 } else { 63 })) as! u32;
            if p.lo >= 0 && p.hi < 1 << 30 && n <= 30 && (!w32 || p.hi << n <= 0xFFFFFFFF) { r = SsaBounds { lo: p.lo << n, hi: p.hi << n }; }
        }
    } else if depth > 0 && s.tries > 0 && (x.op == 0x7C || x.op == 0x6A) {
        s.tries -= 1;
        let y = ssa_sum(ssa_known(s, b, x.a, depth - 1), ssa_known(s, b, x.b, depth - 1));
        if x.op == 0x7C { r = SsaBounds { lo: max(r.lo, y.lo), hi: min(r.hi, y.hi) }; }
        else if y.lo >= 0 && y.hi <= 0xFFFFFFFF { r = y; }
    } else if depth > 0 && s.tries > 0 && x.op == 0x7D {
        s.tries -= 1;
        let y = ssa_known(s, b, x.b, depth - 1);
        let less = SsaBounds { lo: if y.hi == SSA_HIGHEST { SSA_LOWEST } else { -y.hi }, hi: if y.lo == SSA_LOWEST { SSA_HIGHEST } else { -y.lo } };
        r = ssa_sum(ssa_known(s, b, x.a, depth - 1), less);
    } else if depth > 0 && s.tries > 0 && x.op == SO_SELECT {
        s.tries -= 1;
        let y = ssa_known(s, b, x.a, depth - 1);
        let z = ssa_known(s, b, x.b, depth - 1);
        r = SsaBounds { lo: max(r.lo, min(y.lo, z.lo)), hi: min(r.hi, max(y.hi, z.hi)) };
    } else if x.op == 0x83 || x.op == 0x71 {
        // `and` with a number that is not negative.
        if depth > 0 {
            let pb = ssa_known(s, b, x.b, depth - 1);
            if pb.lo >= 0 && (x.op == 0x83 || pb.hi <= 0xFFFFFFFF) { r = SsaBounds { lo: 0, hi: min(r.hi, pb.hi) }; }
            let pa = ssa_known(s, b, x.a, depth - 1);
            if pa.lo >= 0 && (x.op == 0x83 || pa.hi <= 0xFFFFFFFF) { r = SsaBounds { lo: 0, hi: min(r.hi, pa.hi) }; }
        }
    }
    return ssa_guards(s, b, v, r);
}

// A comparison with a constant, decided if the bounds do.
fn ssa_decide_compare(s: Ssa&, b: i64, c: i64) -> i64 {
    let x = s.values[c];
    if x.op < 0x46 || x.op > 0x5A || x.op == 0x50 || !ssa_is_const(s, x.b) { return c; }
    s.tries = SSA_BOUND_STEPS;
    let y = ssa_known(s, b, x.a, 4);
    if !ssa_bounded(y) && y.lo < 0 { return c; }
    let w32 = x.op < 0x51;
    let k = x.op - (if w32 { 0x46 } else { 0x51 });
    let signed32 = w32 && (k == 2 || k == 4 || k == 6 || k == 8);
    if w32 && (y.lo < 0 || y.hi > (if signed32 { 0x7FFFFFFF } else { 0xFFFFFFFF })) { return c; }
    // What the comparison would add if it held, or if it did not.
    let n = s.values[x.b].imm;
    if ssa_excludes(y, x.op, true, n) { return ssa_const(s, 0); }
    if ssa_excludes(y, x.op, false, n) { return ssa_const(s, 1); }
    return c;
}

// Whether no number within the bounds makes a comparison come out like this.
fn ssa_excludes(x: SsaBounds, op: u16, holds: bool, n: u64) -> bool {
    let w32 = op < 0x51;
    let k = (if holds { op } else { ssa_opposite(op) }) - (if w32 { 0x46 } else { 0x51 });
    let c = if w32 && !(k == 2 || k == 4 || k == 6 || k == 8) { (n & 0xFFFFFFFF) as! i64 } else { ssa_signed(w32, n) };
    if k == 0 { return c < x.lo || c > x.hi; }
    if k == 1 { return x.lo == x.hi && x.lo == c; }
    if k == 2 { return x.lo >= c && x.lo != SSA_LOWEST; }
    if k == 4 { return x.hi <= c && x.hi != SSA_HIGHEST; }
    if k == 6 { return x.lo > c; }
    if k == 8 { return x.hi < c; }
    // Without signs a negative constant is above every number that is not negative.
    if x.lo < 0 { return false; }
    if c < 0 { return k == 5 || k == 9; }
    if k == 3 { return x.lo >= c; }
    if k == 5 { return x.hi <= c; }
    if k == 7 { return x.lo > c; }
    return x.hi < c;
}

// Whether an address is known to be in the part of memory that is always there.
fn ssa_low_memory(s: Ssa&, address: i64, reach: i64) -> bool {
    s.tries = SSA_BOUND_STEPS;
    let x = ssa_known(s, s.current, address, 4);
    return x.lo >= 0 && x.hi <= max(s.least, MEM64_GUARD_TAIL) as! i64 - reach;
}

// ---- Counters of loops ----

// The locals that a range of instructions sets to anything but themselves plus a small number.
fn ssa_steps_up(m: const wdec::Module&, from: i64, ip: i64) -> bool {
    if ip - 3 < from || m.insns[ip - 1].opcode != 0x7C { return false; }
    let x = m.insns[ip - 3];
    let y = m.insns[ip - 2];
    // Even with one step in each cycle it takes years to count from 2^61 to 2^63.
    return x.opcode == 0x20 && x.a == m.insns[ip].a && y.opcode == 0x42 && y.u64_val >= 1 && y.u64_val <= 16;
}

// Bounds of a local that a loop only counts up: it starts at one of the values from before the loop, and the tests on
// the ways back bound it from above.
fn ssa_count_bounds(s: Ssa&, m: const wdec::Module&, header: i64, variable: i64, phi: i64) {
    var x = SsaBounds { lo: SSA_HIGHEST, hi: SSA_LOWEST };
    let first = s.blocks[header].pred;
    var exact = true;
    for k in 0..s.blocks[header].preds {
        let p = s.pred_pool[first + k];
        if s.blocks[p].rpo >= s.blocks[header].rpo {
            x.hi = max(x.hi, ssa_latch_bound(s, m, p, header, variable));
            continue;
        }
        if !s.pred_live[first + k] { continue; }
        let v = ssa_read(s, p, ssa_translate(s, p, header, variable));
        s.tries = SSA_BOUND_STEPS;
        let y = ssa_known(s, p, v, 3);
        if y.lo != y.hi || x.lo != SSA_HIGHEST && x.lo != y.lo { exact = false; }
        x = SsaBounds { lo: min(x.lo, y.lo), hi: max(x.hi, y.hi) };
    }
    if x.lo < 0 || x.lo > SSA_LARGE { return; }
    // A counter that always starts at one number is that number plus whole rounds.
    if exact && x.hi != SSA_HIGHEST && x.hi > x.lo {
        let step = ssa_round(s, m, header, variable);
        if step > 1 { x.hi -= (x.hi - x.lo) % step; }
    }
    s.values[phi].c = s.bounds.len as! i32;
    s.bounds.push(x);
}

// The most that a local can be on a way back to the start of a loop, from the test at the end of the last block.
fn ssa_latch_bound(s: const Ssa&, m: const wdec::Module&, last: i64, header: i64, variable: i64) -> i64 {
    var p = last;
    var to = header;
    for _ in 0..4 {
        if s.blocks[p].term == SO_BRANCH || s.blocks[p].first >= 0 { break; }
        if s.blocks[p].preds != 1 { return SSA_HIGHEST; }
        to = p;
        p = s.pred_pool[s.blocks[p].pred];
    }
    if s.blocks[p].term != SO_BRANCH || s.blocks[p].s0 == s.blocks[p].s1 || s.blocks[p].last < 0 { return SSA_HIGHEST; }
    let r = s.ranges[s.blocks[p].last];
    var ip = r.to - 1;
    var holds = s.blocks[p].s0 == to;
    while ip >= r.from && m.insns[ip].opcode == 0x45 { holds = !holds; ip -= 1; }
    if ip - 2 < r.from { return SSA_HIGHEST; }
    let v = m.insns[ip - 2];
    let c = m.insns[ip - 1];
    let op = m.insns[ip].opcode;
    if v.opcode != 0x20 && v.opcode != 0x22 || v.a as i64 != variable || c.opcode != 0x42 || op < 0x51 || op > 0x5A { return SSA_HIGHEST; }
    return ssa_narrow(SsaBounds {}, op, holds, c.u64_val).hi;
}

// How much a round of a loop adds to a local, if there is only one way through a short loop. Otherwise 0.
fn ssa_round(s: const Ssa&, m: const wdec::Module&, header: i64, variable: i64) -> i64 {
    if s.blocks[header].body_len > 12 { return 0; }
    var step: i64 = 0;
    var size: i64 = 0;
    for k in 0..s.blocks[header].body_len {
        let b = s.body_pool[s.blocks[header].body + k];
        var ways: i64 = 0;
        for j in 0..ssa_succ_count(s, b) { if ssa_inside(s, ssa_succ(s, b, j), header) { ways += 1; } }
        if ways != 1 { return 0; }
        var r = s.blocks[b].first;
        while r >= 0 {
            size += s.ranges[r].to - s.ranges[r].from;
            if size > 400 { return 0; }
            for ip in s.ranges[r].from..s.ranges[r].to {
                let x = m.insns[ip];
                if (x.opcode == 0x21 || x.opcode == 0x22) && x.a as i64 == variable { step += m.insns[ip - 2].u64_val as! i64; }
            }
            r = s.ranges[r].next;
        }
    }
    return step;
}
