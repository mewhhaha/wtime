// Loops that do the same with each element of arrays take 32 bytes at a time.
// Such a loop stays as it is. An instruction in front of it does as many whole
// steps as it can, and gives the counter that the loop goes on from. It does
// nothing if the arrays overlap or if an address could be wrong.
import std;
import wasm;
import ir;

// What the instruction reads is in `args`: the start, limits, bases, checked
// addresses and values that are the same for every element.
struct Wide {
    size: u8, crc: bool = false, limits: u8 = 0, bases: u8 = 0, checks: u8 = 0, splats: u8 = 0, raws: u8 = 0,
    args: u32 = 0, steps: u32 = 0, count: u32 = 0, apart: u32 = 0, pairs: u32 = 0,
}
// d = x op y. With `from` >= 0 y is memory: base number `from`, 0 is none.
// x and y are steps, or splats from SPLAT on, and registers in the end.
struct Step { op: u8, d: u8 = 0, x: u32 = 0, y: u32 = 0, from: i32 = -1, offset: i32 = 0, users: u32 = 0, last: u32 = 0 }
const SPLAT: i64 = 0x10000;
struct Pair { store: u32, other: u32, distance: i32, both: bool }
struct Ref { base: u32, offset: i32, store: bool }
const V_LOAD: i64 = 0; const V_STORE: i64 = 1; const V_NONE: i64 = 2;
const V_SHL: i64 = 0xf0; const V_SHR: i64 = 0xd0; const V_SAR: i64 = 0xe0;

var wides: Wide[>..] = [];
var steps: Step[>..] = [];
var pairs: Pair[>..] = [];
var lane: u32[>..] = []; // the step that makes a value, plus 1
var limits: u32[>..] = []; var bases: u32[>..] = []; var checks: u32[>..] = []; var check_more: i32[>..] = [];
var splats: u32[>..] = []; var refs: Ref[>..] = [];
var checks_of: i32[>..] = []; // what is added to each checked address, for all loops
var raws: i64 = 0; // bases that are addresses in the program, not HOST values
var counter: i64 = 0; var head: i64 = 0; var size: i64 = 0;

fn list(a: u32[>..]&, v: i64) -> i64 {
    for x, i in a { if x == v { return i; } }
    a.push(v as! u32);
    return a.len - 1;
}
fn outside(v: i64) -> bool { return is_const(v) || ins[v].bb < head; }
fn scaled(v: i64) -> i64 { // log2 of what the counter is multiplied by
    let x .= ins[v];
    if v == counter { return 0; }
    return if x.op == 0x86 && x.a == counter && is_const(x.b) { ins[x.b].imm } else { -1 };
}
// The limit of a test that leaves the loop, 0 if it is another test.
fn limit_of(c: i64, goes_on: bool) -> i64 {
    let x .= ins[c];
    if x.op < 0x46 || x.op > 0x5a || x.op == 0x50 || x.a != counter || !outside(x.b) || (is_const(x.b) && ins[x.b].imm < 0) { return 0; }
    let k: i64 = x.op as i64 - (if x.op >= 0x51 { 0x50 } else { 0x45 });
    // The test for a negative limit is one of 64 bits.
    if x.op < 0x51 && (k == 3 || k == 9) && ins[x.b].bits > 31 { return 0; }
    // i < n, i != n; or it leaves on i >= n, i == n
    if goes_on && (k == 2 || k == 3 || k == 4) { return x.b; }
    if !goes_on && (k == 1 || k == 9 || k == 10) { return x.b; }
    return 0;
}
// v = base + counter * 2^scale + more, with a base from outside of the loop.
fn parts(v: i64) -> i64, i64, i64 { // base, scale or -1, more
    var w = v; var more: i64 = 0;
    if ins[w].op == 0x7c && is_const(ins[w].b) { more = ins[ins[w].b].imm; w = ins[w].a; }
    if ins[w].op != 0x7c || !fits32(more) { return 0, -1, 0; }
    var b: i64 = ins[w].a; var i: i64 = ins[w].b;
    if !outside(b) { let t = b; b = i; i = t; }
    let s = scaled(i);
    return b, if outside(b) && s <= 3 { s } else { -1 }, more;
}
fn check(v: i64) -> bool {
    let b, s, more = parts(v);
    if s < 0 { return false; }
    for x, j in checks { if x == b && check_more[j] == more { return true; } }
    checks.push(b as! u32); check_more.push(more as! i32);
    return true;
}
fn memory(v: i64, store: bool) -> i64, i64 { // base number, offset
    let x .= ins[v];
    var from: i64 = x.a; var scale = x.imm >> 40; var offset = sext32(x.imm); var raw = false;
    if x.c == 0 {
        let b, s, more = parts(x.a);
        from = b; scale = s; offset += more; raw = true;
        if s < 0 || !fits32(offset) { return -1, 0; }
    } else if x.c != counter { return -1, 0; }
    if (1 << scale) != size || !outside(from) { return -1, 0; }
    let base: i64 = if from == 0 { 0 } else { list(bases, from) + 1 };
    if raw { raws |= 1 << base; }
    for r in refs {
        if !r.store && !store { continue; }
        // A step must not write what another element of it reads or writes.
        let far = if store { offset - r.offset } else { (r.offset as i64) - offset };
        let s = if store { base } else { r.base as i64 }; let o = if store { r.base as i64 } else { base };
        if s == o { if (far > 0 && far < 32) || (r.store && far < 0 && far > -32) { return -1, 0; } }
        else { pairs.push(Pair { store: s as! u32, other: o as! u32, distance: far as! i32, both: r.store }); }
    }
    refs.push(Ref { base: base as! u32, offset: offset as! i32, store: store });
    return base, offset;
}
// The number of the step whose result this is, or a splat.
fn operand_step(v: i64) -> i64 {
    if lane[v] != 0 { return lane[v] - 1; }
    if v == 0 || !outside(v) || is_float(v) { return -1; }
    return SPLAT + list(splats, v);
}
fn size_code(first: i64) -> i64 { return first + ctz(size as! u64); }
// The operation for elements, 0 if there is none that gives the same low bytes.
fn wide_op(op: i64) -> i64 {
    let wide = op >= 0x79;
    let k = op - (if wide { 0x79 } else { 0x67 });
    if size == 8 && !wide { return 0; }
    if k == 3 { return if size == 8 { 0xd4 } else { size_code(0xfc) }; }
    if k == 4 { return size_code(0xf8); }
    if k == 10 { return 0xdb; }
    if k == 11 { return 0xeb; }
    if k == 12 { return 0xef; }
    let whole = size == (if wide { 8 } else { 4 });
    if k == 13 && size >= 2 { return V_SHL; }
    if k == 15 && whole { return V_SHR; }
    if k == 14 && whole && !wide { return V_SAR; }
    if k >= 16 && whole { return V_NONE; }
    return 0;
}
fn instruction(v: i64) -> bool {
    let x .= ins[v]; let op: i64 = x.op;
    if op == CHECK { return x.b == 0 && check(x.a); }
    if op >= 0x28 && op <= 0x35 {
        if x.ty == F32 || x.ty == F64 { return false; }
        let _, n, _ = load_type(op);
        if n != size { return false; }
        let base, offset = memory(v, false);
        if base < 0 { return false; }
        steps.push(Step { op: V_LOAD as! u8, from: base as! i32, offset: offset as! i32 });
        lane[v] = steps.len as! u32;
        return true;
    }
    if op >= 0x36 && op <= 0x3e {
        if store_bytes(op) != size { return false; }
        let what = operand_step(x.b);
        let base, offset = memory(v, true);
        if base < 0 || what < 0 { return false; }
        steps.push(Step { op: V_STORE as! u8, from: base as! i32, offset: offset as! i32, x: what as! u32 });
        return true;
    }
    if op == 0xa7 || op == 0xac { if size < 8 { lane[v] = lane[x.a]; } return true; } // the low bytes are the same
    if !only_value(op) { return false; }
    if op >= 0x67 && op <= 0x8a {
        // Values made of the counter are for addresses alone: no step uses them.
        if lane[x.a] == 0 && lane[x.b] == 0 { return true; }
        let code = wide_op(op);
        if code == 0 { return true; }
        let a = operand_step(x.a);
        let shift = code == V_SHL || code == V_SHR || code == V_SAR || code == V_NONE;
        if shift && !is_const(x.b) { return true; }
        let b = if shift { ins[x.b].imm } else { operand_step(x.b) };
        if a < 0 || b < 0 { return true; }
        if code == V_NONE {
            // A rotation is two shifts.
            let left = if op == 0x77 || op == 0x89 { b } else { size * 8 - b };
            steps.push(Step { op: V_SHL as! u8, x: a as! u32, y: left as! u32 });
            steps.push(Step { op: V_SHR as! u8, x: a as! u32, y: (size * 8 - left) as! u32 });
            steps.push(Step { op: 0xeb, x: (steps.len - 2) as! u32, y: (steps.len - 1) as! u32 });
        } else { steps.push(Step { op: code as! u8, x: a as! u32, y: b as! u32 }); }
        lane[v] = steps.len as! u32;
        return true;
    }
    return (op >= 0x45 && op <= 0x5a) || op == SELECT || op == HOST;
}
fn counts(phi: i64) -> bool {
    let again: i64 = phi_ops[ins[phi].imm + 1];
    let x .= ins[again];
    return (x.op == 0x7c || x.op == 0x6a) && x.a == phi && is_const(x.b) && ins[x.b].imm == 1;
}
// state = table[(state ^ byte) & 255] ^ (state >> 8), as in CRC-32. Gives the
// load from the table, and makes a step of the load of the byte.
var crc_byte: i64 = 0; // the load of the byte
fn crc_table(state: i64) -> i64 {
    let x = ins[phi_ops[ins[state].imm + 1]];
    if x.op != 0x73 { return 0; }
    var t: i64 = x.a; var s: i64 = x.b;
    if ins[t].op != 0x28 { let y = t; t = s; s = y; }
    if ins[t].op != 0x28 || ins[s].op != 0x76 || ins[s].a != state || !is_const(ins[s].b) || ins[ins[s].b].imm != 8 { return 0; }
    if (ins[t].imm >> 40) != 2 || !outside(ins[t].a) { return 0; }
    let i = ins[ins[t].c];
    var byte_load: i64 = 0;
    if i.op == 0x73 { byte_load = if low_byte(i.a, state) { i.b } else if low_byte(i.b, state) { i.a } else { 0 }; }
    else if i.op == 0x71 && is_const(i.b) && ins[i.b].imm == 255 && ins[i.a].op == 0x73 {
        let y .= ins[i.a];
        byte_load = if y.a == state { y.b } else if y.b == state { y.a } else { 0 };
    }
    if ins[byte_load].op != 0x2d && ins[byte_load].op != 0x31 { return 0; }
    let base, offset = memory(byte_load, false);
    if base < 0 { return 0; }
    steps.push(Step { op: 0, from: base as! i32, offset: offset as! i32 });
    crc_byte = byte_load;
    return t;
}
fn low_byte(v: i64, of: i64) -> bool { let x .= ins[v]; return x.op == 0x71 && x.a == of && is_const(x.b) && ins[x.b].imm == 255; }
fn try_loop(l: i64) {
    let x .= loops[l];
    head = x.header;
    let h .= blocks[head];
    if h.preds != 2 || h.phis == 0 || x.last - head > 12 { return; }
    counter = h.phis;
    var state: i64 = ins[counter].next;
    if state != 0 {
        if ins[state].next != 0 { return; }
        if !counts(counter) { let t = counter; counter = state; state = t; }
    }
    if !counts(counter) { return; }
    let first: i64 = phi_ops[ins[counter].imm];
    limits.clear(); bases.clear(); checks.clear(); check_more.clear(); splats.clear(); refs.clear(); raws = 0;
    let from = steps.len; let apart = pairs.len;
    size = 0;
    var b = head;
    while true {
        let y .= blocks[b];
        if size == 0 { var v: i64 = y.first; while v != 0 { if ins[v].op >= 0x36 && ins[v].op <= 0x3e { size = store_bytes(ins[v].op); break; } v = ins[v].next; } }
        if y.term != BR && y.term != JMP { return; }
        var on: i64 = edges[y.e0].to;
        if y.term == BR {
            let other: i64 = edges[y.e1].to;
            let leaves = blocks[on].cold || on < head || on > x.last;
            if !leaves && !blocks[other].cold && other >= head && other <= x.last { return; }
            let n = limit_of(y.cond, !leaves);
            if n == 0 { return; }
            let _ = list(limits, n);
            if leaves { on = other; }
        }
        if on == head { break; }
        if blocks[on].preds != 1 || blocks[on].cold { return; }
        b = on;
    }
    if limits.len == 0 || (size == 0) == (state == 0) { return; }
    var table: i64 = 0;
    if state != 0 {
        size = 1;
        table = crc_table(state);
        if table == 0 { return; }
    }
    b = head;
    while true {
        var v: i64 = blocks[b].first;
        while v != 0 {
            if !(if state == 0 { instruction(v) } else if ins[v].op == CHECK { ins[v].b == 0 && check(ins[v].a) } else { v == table || v == crc_byte || only_value(ins[v].op) }) { steps.resize(from, Step { op: 0 }); pairs.resize(apart, Pair { store: 0, other: 0, distance: 0, both: false }); return; }
            v = ins[v].next;
        }
        let y .= blocks[b];
        var on: i64 = edges[y.e0].to;
        if y.term == BR && (blocks[on].cold || on < head || on > x.last) { on = edges[y.e1].to; }
        if on == head { break; }
        b = on;
    }
    // There are twelve registers for what it reads.
    if limits.len + bases.len * 2 + checks.len + splats.len > (if state != 0 { 9 } else { 11 }) || (state == 0 && !finish(from)) { steps.resize(from, Step { op: 0 }); pairs.resize(apart, Pair { store: 0, other: 0, distance: 0, both: false }); return; }
    if state != 0 {
        // The first step is where the bytes are, the second where the table is.
        let t: i64 = ins[table].a;
        steps.push(Step { op: 0, from: if t == 0 { 0 } else { (list(bases, t) + 1) as! i32 }, offset: sext32(ins[table].imm) as! i32 });
        splats.push(phi_ops[ins[state].imm]);
    }
    let start = args.len;
    args.push(first as! u32);
    for y in limits { args.push(y); }
    for y in bases { args.push(y); }
    for y in checks { args.push(y); }
    for y in splats { args.push(y); }
    for i in start..args.len { use(args[i]); }
    let c_at = checks_of.len;
    for y in check_more { checks_of.push(y); }
    let made = mk(WIDE, I64, ins[first].bits, 0, start, args.len - start, wides.len, x.pre);
    wides.push(Wide { size: size as! u8, crc: state != 0, limits: limits.len as! u8, bases: bases.len as! u8, checks: checks.len as! u8, splats: splats.len as! u8, raws: raws as! u8,
        args: c_at as! u32, steps: from as! u32, count: (steps.len - from) as! u32, apart: apart as! u32, pairs: (pairs.len - apart) as! u32 });
    link(made);
    phi_ops[ins[counter].imm] = made as! u32;
    uses[made] = 1; uses[first] -= 1;
    if state != 0 {
        let sum = mk(SECOND, I32, 32, made, 0, 0, 0, x.pre);
        link(sum); use(made);
        uses[phi_ops[ins[state].imm]] -= 1; uses[sum] = 1;
        phi_ops[ins[state].imm] = sum as! u32;
    }
    loops[l].depth = loops[x.parent].depth; // little is left for it
}
fn shifts(op: i64) -> bool { return op == V_SHL || op == V_SHR || op == V_SAR; }
// Leaves out what no store needs, joins loads with their users, and gives the
// steps registers.
fn finish(from: i64) -> bool {
    if steps.len - from > 200 { return false; }
    var i = steps.len;
    while i > from {
        i -= 1;
        let s = steps[i]; let op: i64 = s.op;
        if op == V_LOAD && s.users == 0 { return false; } // it could trap
        if op != V_STORE && s.users == 0 { steps[i].op = V_NONE as! u8; continue; }
        if op == V_LOAD { continue; }
        if s.x < SPLAT { need(s.x, i); }
        if op != V_STORE && !shifts(op) && s.y < SPLAT { need(s.y, i); }
    }
    var free: i64 = (1 << (16 - splats.len)) - 1;
    var written: i64 = -1;
    for k in from..steps.len {
        let s .= steps[k]; let op: i64 = s.op;
        if op == V_NONE { continue; }
        if op == V_STORE { written = k; }
        if op != V_LOAD {
            let both = op != V_STORE && !shifts(op);
            if both && !(op >= 0xf8 && op <= 0xfb) && alone(s.x, written) { let t = s.x; s.x = s.y; s.y = t; }
            // The load moves here, so nothing may be written in between.
            if both && alone(s.y, written) { s.from = steps[s.y].from; s.offset = steps[s.y].offset; steps[s.y].op = V_NONE as! u8; free |= 1 << steps[s.y].d; }
            else if both { s.y = register(s.y, k, free) as! u32; }
            s.x = register(s.x, k, free) as! u32;
        }
        if op == V_STORE { continue; }
        if free == 0 { return false; }
        s.d = ctz(free as! u64) as! u8;
        free &= free - 1;
    }
    return true;
}
fn need(x: i64, by: i64) { steps[x].users += 1; if steps[x].last == 0 { steps[x].last = by as! u32; } }
fn alone(x: i64, written: i64) -> bool { return x < SPLAT && steps[x].op == V_LOAD && steps[x].users == 1 && x > written; }
fn register(x: i64, by: i64, free: i64&) -> i64 {
    if x >= SPLAT { return 15 - (x - SPLAT); }
    if steps[x].last == by { free |= 1 << steps[x].d; }
    return steps[x].d;
}
fn widen_loops() {
    wides.clear(); steps.clear(); pairs.clear(); checks_of.clear();
    if loops.len == 1 { return; }
    lane.clear(); lane.resize(ins.len, 0);
    for l in 1..loops.len {
        // Loops come in the order of their start, so what is inside follows.
        if l + 1 < loops.len && loops[l + 1].parent == l { continue; }
        try_loop(l);
    }
}
