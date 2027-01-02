namespace waot;

import std;
import aot.x64_ssa;
import aot.x64_ssa_alloc;

// Computes values where they are needed. A program often reads all fields of a record and then finds that only a rare
// branch wants them. Here a load that all its users come after moves down to the last block above them, if that runs less
// often, and a load without users goes away.
//
// Before that, loads of the same fields from two places, or from one place with constants for another case, become loads
// from an address that depends on the way taken. The constants go to a table for that. This is what reading a record
// with a default value looks like, and the fields can then move or go away one by one.
//
// An access outside of memory has to stop the program at the same point as before. So a load only moves if another access
// that stays reaches at least as far from the same address, and is certain to come before anything the program does next.

const SINK_FREQ: f64 = 0.9;  // the most of its frequency that a block may have to take a value from another one
const SINK_BLOCKS: i64 = 40; // the most blocks that a load can move over

root struct SsaSink {
    near: i64[>..] = [],    // the last block above all users of a value, or -1
    reach: i64[>..] = [],   // how far the accesses below here go from an address, before anything else happens
    run: i64[>..] = [],     // the number of the run of accesses that `reach` is about
    base: i64[>..] = [],    // the last access that stays and comes from an address, or -1
    above: i64[>..] = [],   // of such an access, the one before it
    covered: bool[>..] = [],
    place: i64[>..] = [],   // where a load is in the list
    calm: i64[>..] = [],    // of each block, where the last instruction is that shows
    moved: i64[>..] = [],   // values that change their block, in reverse order
    next: i64[>..] = [],    // the value that moves to the same block after this one
    first: i64[>..] = [],   // of each block, the first value that moves to its start
    last: i64[>..] = [],    // and the one that moves to its end
    group: i64[>..] = [],   // phis that become loads
}

// Puts the values that changed their block into place: at the start of the new one, in the order that they had, or at its end.
fn sink_rebuild(s: Ssa&, k: SsaSink&) {
    s.work.clear();
    s.work.append(s.list);
    s.list.clear();
    for b in s.order {
        let lo = s.blocks[b].lo;
        let hi = s.blocks[b].hi;
        s.blocks[b].lo = s.list.len;
        var v = k.first[b];
        while v >= 0 { s.list.push(v); v = k.next[v]; }
        for i in lo..hi { let o = s.work[i]; if s.values[o].bb as i64 == b { s.list.push(o); } }
        v = k.last[b];
        while v >= 0 { s.list.push(v); v = k.next[v]; }
        s.blocks[b].hi = s.list.len;
        k.first[b] = -1;
        k.last[b] = -1;
    }
}

fn sink_meet(s: const Ssa&, x: i64, y: i64) -> i64 {
    if x < 0 { return y; }
    var a = x;
    var b = y;
    while a != b {
        while s.blocks[a].rpo > s.blocks[b].rpo { a = s.blocks[a].idom; }
        while s.blocks[b].rpo > s.blocks[a].rpo { b = s.blocks[b].idom; }
    }
    return a;
}

// Whether an instruction can change memory.
fn sink_writes(s: const Ssa&, v: i64) -> bool {
    let x = s.values[v];
    if x.op == SO_CALL { return x.scale == 1 || s.writes_mem[x.imm as! i64]; }
    return x.op == SO_CAS || x.op == SO_COPY || x.op == SO_CLEAR || x.op == 0x40 || x.op == 0xFC0A || x.op == 0xFC0B || ssa_stores(x.op);
}

// Whether an instruction can change Wasm global g.
fn sink_writes_global(s: const Ssa&, v: i64, g: i64) -> bool {
    let x = s.values[v];
    if x.op == 0x24 { return (x.imm as i64) == g; }
    if x.op == SO_CALL {
        if x.scale == 1 { return true; }
        let f = x.imm as! i64;
        return if g < 64 { (s.writes_gmask[f] >> (g as u32) & 1) != 0 } else { s.writes_ghi[f] };
    }
    return false;
}

// Whether something outside of the function can see that an instruction was reached.
fn sink_shows(s: const Ssa&, op: u16) -> bool {
    return op == SO_CALL || op == SO_CAS || op == SO_CHECK && !s.exact || op == SO_COPY || op == SO_CLEAR || op == 0x24 || op == 0x40 || op == 0xFC0A || op == 0xFC0B
        || ssa_stores(op) || ssa_can_trap(op) || ssa_lane_loads(op);
}

// Operations on one value that cost an instruction and cannot stop the program.
fn sink_simple(s: const Ssa&, x: const SsaValue&) -> bool {
    if x.a < 0 || x.c >= 0 || ssa_is_const(s, x.a) { return false; }
    if x.op == 0xA7 || x.op == 0xAC || x.op == 0xAD || x.op == 0xFD1D { return true; }
    let known = x.op >= 0x46 && x.op <= 0x5A || x.op >= 0x6A && x.op <= 0x6C || x.op >= 0x71 && x.op <= 0x78 || x.op >= 0x7C && x.op <= 0x7E
        || x.op >= 0x83 && x.op <= 0x8A;
    return known && x.b >= 0 && ssa_is_const(s, x.b);
}

// Finds the loads that can move: those that never go beyond memory, or only where another access does too.
fn sink_cover(s: Ssa&, k: SsaSink&) {
    var run: i64 = 0;
    for b in s.order {
        if !s.blocks[b].reached { continue; }
        run += 1;
        var i = s.blocks[b].hi;
        while i > s.blocks[b].lo {
            i -= 1;
            let v = s.list[i];
            let x = s.values[v];
            if !ssa_loads(x.op) { if sink_shows(s, x.op) { run += 1; } continue; }
            let end = (x.b as i64) + ssa_load_size(x.op);
            if !s.guarded || x.a < 0 && x.b >= 0 && end <= s.least as! i64 { k.covered[v] = true; continue; }
            if x.a < 0 || x.scale != 0 { continue; }
            if k.run[x.a] == run && k.reach[x.a] >= end { k.covered[v] = true; continue; }
            k.run[x.a] = run;
            k.reach[x.a] = end;
        }
        if !s.guarded { continue; }
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let v = s.list[i];
            let x = s.values[v];
            if !ssa_loads(x.op) || x.a < 0 || x.scale != 0 || k.covered[v] { continue; }
            let end = (x.b as i64) + ssa_load_size(x.op);
            var o = k.base[x.a];
            while o >= 0 {
                let y = s.values[o];
                if ssa_dominates(s, y.bb, b) && (y.b as i64) + ssa_load_size(y.op) >= end { k.covered[v] = true; break; }
                o = k.above[o];
            }
            if !k.covered[v] { k.above[v] = k.base[x.a]; k.base[x.a] = v; }
        }
    }
}

// Whether memory stays the same from the end of a block to the start of one that it dominates.
fn sink_quiet(s: Ssa&, from: i64, to: i64) -> bool {
    s.mark += 1;
    s.work.clear();
    s.work.push(to);
    var i: i64 = 0;
    while i < s.work.len {
        let b = s.work[i];
        i += 1;
        for j in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + j];
            if p == from || !ssa_reaches(s, p, b) || s.marks[p] == s.mark { continue; }
            if s.work.len > SINK_BLOCKS { return false; }
            s.marks[p] = s.mark;
            for at in s.blocks[p].lo..s.blocks[p].hi { if s.values[s.list[at]].live && sink_writes(s, s.list[at]) { return false; } }
            s.work.push(p);
        }
    }
    return true;
}

// Whether Wasm global g stays the same from the end of a block to the start of one that it dominates.
fn sink_quiet_global(s: Ssa&, from: i64, to: i64, g: i64) -> bool {
    s.mark += 1;
    s.work.clear();
    s.work.push(to);
    var i: i64 = 0;
    while i < s.work.len {
        let b = s.work[i];
        i += 1;
        for j in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + j];
            if p == from || !ssa_reaches(s, p, b) || s.marks[p] == s.mark { continue; }
            if s.work.len > SINK_BLOCKS { return false; }
            s.marks[p] = s.mark;
            for at in s.blocks[p].lo..s.blocks[p].hi { if s.values[s.list[at]].live && sink_writes_global(s, s.list[at], g) { return false; } }
            s.work.push(p);
        }
    }
    return true;
}

// ---- Loads from two places ----

const SINK_TABLE: i64 = 256; // the most bytes of constants for one record

// Whether a load reads a constant back from a table as it is.
fn sink_holds(op: u16, c: const SsaValue&) -> bool {
    if op == 0x28 { return c.ty == ST_INT && c.imm <= 0xFFFFFFFF; }
    if op == 0x2D { return c.ty == ST_INT && c.imm <= 0xFF; }
    if op == 0x2F { return c.ty == ST_INT && c.imm <= 0xFFFF; }
    return op == 0x29 && c.ty == ST_INT || op == 0x2A && c.ty == ST_F32 || op == 0x2B && c.ty == ST_F64;
}

// The block with the last instructions before the end of p, if there is only one way from it.
fn sink_source(s: const Ssa&, from: i64) -> i64 {
    var p = from;
    while s.blocks[p].lo == s.blocks[p].hi && s.blocks[p].phis < 0 && s.blocks[p].preds == 1 {
        let o = s.pred_pool[s.blocks[p].pred];
        if s.blocks[o].term != SO_JUMP { break; }
        p = o;
    }
    return p;
}

// Whether each way into a block gives a phi a constant, or a load that nothing else uses and that could as well come at the
// end of that way. The first such load has the place of the value in the record.
fn sink_gathers(s: const Ssa&, k: const SsaSink&, b: i64, phi: i64) -> bool, i64 {
    let x = s.values[phi];
    var load: i64 = -1;
    for j in 0..x.b {
        let v = s.args[x.a + j];
        if v < 0 { return false, -1; }
        let y = s.values[v];
        if y.op == SO_CONST { continue; }
        let p = sink_source(s, s.pred_pool[s.blocks[b].pred + j]);
        if !ssa_loads(y.op) || y.uses != 1 || y.a < 0 || y.scale != 0 || y.bb as i64 != p || k.place[v] < k.calm[p] { return false, -1; }
        if load < 0 { load = v; } else if s.values[load].op != y.op { return false, -1; }
    }
    if load < 0 { return false, -1; }
    for j in 0..x.b { let y = s.values[s.args[x.a + j]]; if y.op == SO_CONST && !sink_holds(s.values[load].op, y) { return false, -1; } }
    return true, load;
}

fn sink_add(s: Ssa&, k: SsaSink&, v: SsaValue) -> i64 {
    let id = s.values.len;
    s.values.push(v);
    k.place.push(0);
    k.next.push(-1);
    return id;
}

// Turns phis of a block whose values come from the same places into loads.
fn sink_gather(s: Ssa&, k: SsaSink&, b: i64) -> bool {
    var some = false;
    var from = s.blocks[b].phis;
    while from >= 0 {
        let start = from;
        from = s.values[from].next;
        if !s.values[start].live || s.values[start].same >= 0 { continue; }
        let fits, load = sink_gathers(s, k, b, start);
        if !fits { continue; }
        // The others that belong to the same record.
        k.group.clear();
        k.group.push(start);
        let ways = s.values[start].b as i64;
        let at = s.values[load].b as i64;
        var least = at;
        var most = at + ssa_load_size(s.values[load].op);
        var other = from;
        while other >= 0 {
            let phi = other;
            other = s.values[phi].next;
            if !s.values[phi].live || s.values[phi].same >= 0 { continue; }
            let also, second = sink_gathers(s, k, b, phi);
            if !also { continue; }
            let here = s.values[second].b as i64;
            var alike = true;
            for j in 0..ways {
                let one = s.values[s.args[s.values[start].a + j]];
                let two = s.values[s.args[s.values[phi].a + j]];
                if (one.op == SO_CONST) != (two.op == SO_CONST) || one.op != SO_CONST && (one.a != two.a || two.b - one.b != here - at) { alike = false; break; }
            }
            let low = min(least, here);
            let high = max(most, here + ssa_load_size(s.values[second].op));
            if !alike || high - low > SINK_TABLE { continue; }
            least = low;
            most = high;
            k.group.push(phi);
        }
        if k.group.len < 2 { continue; }
        some = true;
        // The address for each way.
        let args = s.args.len;
        for _ in 0..ways { s.args.push(-1); }
        var zero = true;
        for j in 0..ways {
            let p = s.pred_pool[s.blocks[b].pred + j];
            let one = s.args[s.values[start].a + j] as i64;
            var base: i64 = -1;
            if s.values[one].op != SO_CONST {
                base = s.values[one].a as i64;
                let more = s.values[one].b as i64 - at;
                if more != 0 {
                    let c = sink_add(s, k, SsaValue { op: SO_CONST, zero: more > 0, live: true, imm: more as! u64, bb: p as! i32, uses: 1, .. });
                    base = sink_add(s, k, SsaValue { op: 0x7C, live: true, a: base as! i32, b: c as! i32, bb: p as! i32, .. });
                    s.values[s.values[base].a].uses += 1;
                    k.next[base] = k.last[p];
                    k.last[p] = base;
                }
            } else {
                // What the table holds: the bytes from `least` on.
                while s.tables.len & 7 != 0 { s.tables.push(0); }
                let table = s.tables.len;
                s.tables.resize(table + most - least, 0);
                for phi in k.group {
                    let known, l = sink_gathers(s, k, b, phi);
                    if !known { s.failed = true; return false; }
                    let c = s.values[s.args[s.values[phi].a + j]];
                    for i in 0..ssa_load_size(s.values[l].op) { s.tables[table + s.values[l].b as i64 - least + i] = (c.imm >> (8 * i) as! u32) as! u8; }
                }
                base = sink_add(s, k, SsaValue { op: SO_RECORD, live: true, c: least as! i32, imm: (table as! u64) << 32 | (most - least) as! u64, bb: p as! i32, .. });
                k.next[base] = k.last[p];
                k.last[p] = base;
            }
            s.values[base].uses += 1;
            if !s.values[base].zero { zero = false; }
            s.args[args + j] = base;
        }
        let address = sink_add(s, k, SsaValue { op: SO_PHI, zero: zero, live: true, a: args as! i32, b: ways as! i32, bb: b as! i32, uses: k.group.len as! i32, .. });
        for j in 0..ways { if s.values[s.args[args + j]].hint < 0 { s.values[s.args[args + j]].hint = address as! i32; } }
        for phi in k.group {
            let x = s.values[phi];
            var op: u16 = 0;
            var disp: i32 = 0;
            for j in 0..ways {
                let v = s.args[x.a + j];
                s.values[v].uses -= 1;
                if s.values[v].op == SO_CONST { continue; }
                if op == 0 { op = s.values[v].op; disp = s.values[v].b; }
                s.values[v].live = false;
                s.values[s.values[v].a].uses -= 1;
            }
            s.values[phi].op = op;
            s.values[phi].a = address as! i32;
            s.values[phi].b = disp;
            s.values[phi].zero = op != 0x29 && x.ty == ST_INT;
            k.place[phi] = s.blocks[b].lo - 1;
        }
        // The phis that are left, and the new one.
        var rest: i64 = -1;
        var phi = s.blocks[b].phis;
        while phi >= 0 {
            let next = s.values[phi].next as i64;
            if s.values[phi].op == SO_PHI { s.values[phi].next = rest as! i32; rest = phi; }
            else { k.next[phi] = k.first[b]; k.first[b] = phi; }
            phi = next;
        }
        s.values[address].next = rest as! i32;
        s.blocks[b].phis = address;
        from = rest;
    }
    return some;
}

fn sink_gather_all(s: Ssa&, k: SsaSink&) {
    k.place.resize(s.values.len, 0);
    k.next.resize(s.values.len, -1);
    k.calm.resize(s.blocks.len, 0);
    k.last.resize(s.blocks.len, -1);
    var some = false;
    for b in s.order {
        if !s.blocks[b].reached { continue; }
        // From where on nothing can tell whether a load comes later.
        k.calm[b] = s.blocks[b].lo - 1;
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let v = s.list[i];
            k.place[v] = i;
            if s.values[v].live && sink_shows(s, s.values[v].op) { k.calm[b] = i; }
        }
        if s.blocks[b].preds >= 2 && s.blocks[b].body_len == 0 && sink_gather(s, k, b) { some = true; }
    }
    if some { sink_rebuild(s, k); }
}

fn ssa_sink(s: Ssa&) {
    var k = SsaSink {};
    k.first.resize(s.blocks.len, -1);
    s.tables.clear();
    sink_gather_all(s, k);
    let count = s.values.len;
    k.near.resize(count, -1);
    k.reach.resize(count, 0);
    k.run.resize(count, 0);
    k.base.resize(count, -1);
    k.above.resize(count, -1);
    k.covered.resize(count, false);
    sink_cover(s, k);
    s.marks.clear();
    s.marks.resize(s.blocks.len, 0);
    s.mark = 0;
    // What passes from block to block is needed at the end of the one it comes from.
    for b in s.order {
        if !s.blocks[b].reached { continue; }
        var phi = s.blocks[b].phis;
        while phi >= 0 {
            let x = s.values[phi];
            if x.live && x.same < 0 {
                for j in 0..x.b {
                    let v = s.args[x.a + j];
                    if v >= 0 { k.near[v] = sink_meet(s, k.near[v], s.pred_pool[s.blocks[b].pred + j]); }
                }
            }
            phi = x.next;
        }
        let term = s.blocks[b].term;
        if term == SO_BRANCH || term == SO_TABLE { let v = s.blocks[b].cond; k.near[v] = sink_meet(s, k.near[v], b); }
        if term == SO_RET { for j in 0..s.results { let v = s.args[s.blocks[b].cond + j]; k.near[v] = sink_meet(s, k.near[v], b); } }
    }
    var from: i64 = -1;
    var to: i64 = -1;
    var quiet = false;
    var r = s.order.len;
    while r > 0 {
        r -= 1;
        let b = s.order[r];
        if !s.blocks[b].reached { continue; }
        var written = false; // whether something below in this block changes memory
        var gwritten: u64 = 0; // globals 0..63 changed below in this block
        var gwritten_hi = false; // whether a global >= 64 is changed below in this block
        var i = s.blocks[b].hi;
        while i > s.blocks[b].lo {
            i -= 1;
            let v = s.list[i];
            let x = s.values[v];
            if !x.live { continue; }
            let load = ssa_loads(x.op);
            let gget = x.op == 0x23;
            if (load && k.covered[v] || gget) && x.uses == 0 {
                s.values[v].live = false;
                if load && x.a >= 0 { s.values[x.a].uses -= 1; }
                continue;
            }
            var place = b;
            let below = k.near[v];
            // Users that only this block leads to since a branch was decided may be below one that is above it.
            if below >= 0 && below != b && ssa_dominates(s, b, below) && s.blocks[below].freq < s.blocks[b].freq * SINK_FREQ {
                if !load && !gget && sink_simple(s, x) { place = below; }
                else if load && k.covered[v] && !written {
                    if from != b || to != below { from = b; to = below; quiet = sink_quiet(s, b, below); }
                    if quiet { place = below; }
                } else if gget && s.blocks[below].depth <= s.blocks[b].depth {
                    let g = x.imm as i64;
                    let g_clean = if g < 64 { (gwritten >> (g as u32) & 1) == 0 } else { !gwritten_hi };
                    if g_clean && sink_quiet_global(s, b, below, g) { place = below; }
                }
            }
            if place != b { s.values[v].bb = place as! i32; k.moved.push(v); }
            else {
                if sink_writes(s, v) { written = true; }
                if x.op == 0x24 {
                    let g = x.imm as i64;
                    if g < 64 { gwritten |= (1 as u64) << (g as u32); } else { gwritten_hi = true; }
                } else if x.op == SO_CALL {
                    if x.scale == 1 { gwritten = ~(0 as u64); gwritten_hi = true; }
                    else {
                        let f = x.imm as! i64;
                        gwritten |= s.writes_gmask[f];
                        if s.writes_ghi[f] { gwritten_hi = true; }
                    }
                }
            }
            if x.op == SO_CALL {
                let is_cas = x.scale == 0 && (x.imm as i64) == s.cas_func;
                for j in 0..x.b {
                    if is_cas && j == 1 { continue; }
                    let o = s.args[x.a + j];
                    k.near[o] = sink_meet(s, k.near[o], place);
                }
                continue;
            }
            var ops: i64[3] = [-1; 3];
            let n = ssa_operands(s, v, ops);
            for j in 0..n { k.near[ops[j]] = sink_meet(s, k.near[ops[j]], place); }
        }
    }
    if k.moved.len == 0 { return; }
    k.next.resize(count, -1);
    for v in k.moved {
        let b = s.values[v].bb as i64;
        k.next[v] = k.first[b];
        k.first[b] = v;
    }
    sink_rebuild(s, k);
}
