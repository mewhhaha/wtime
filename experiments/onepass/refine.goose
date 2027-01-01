// Orders long sums. a + b + c + d is added in the order of the source, so if a
// is the last to be known, everything waits for it and for three additions
// more. In loops where a depends on the round before, as in hash functions,
// that decides how fast they are. Here what is known first is added first.
import std;
import ir;

const EARLY: i64 = -64; // when values from before a loop are known, in cycles from its start
var ready: i32[>..] = [];
var inner: bool[>..] = []; // belongs to the sum that uses it
var parts: u32[>..] = [];
var nodes: u32[>..] = [];

inline fn sums(op: i64) -> bool { return op == 0x6a || op == 0x7c || op == 0x73 || op == 0x85; }
fn latency(op: i64) -> i64 {
    if op >= 0x28 && op <= 0x35 { return 5; }
    if op == 0x6c || op == 0x7e { return 3; }
    if (op >= 0x6d && op <= 0x70) || (op >= 0x7f && op <= 0x82) { return 20; }
    if op >= 0x8b && op <= 0xbf && op != 0xa7 && op != 0xac { return 4; }
    return 1;
}
fn known(v: i64, l: i64) -> i64 {
    let op: i64 = ins[v].op;
    if v == 0 || op == CONST || op == PARAM { return EARLY; }
    let own: i64 = blocks[ins[v].bb].loop_id;
    if own == l { return ready[v]; }
    return if loops[own].depth < loops[l].depth { EARLY } else { 0 };
}
fn ready_phi(b: i64, phi: i64, again: bool) -> i64 {
    let l: i64 = blocks[b].loop_id;
    let start = l != 0 && loops[l].header == b;
    if start && !again { return EARLY; }
    var r = EARLY;
    for i in (if start { 1 } else { 0 })..blocks[b].preds { r = max(r, known(phi_ops[ins[phi].imm + i], l)); }
    return r;
}
fn times(again: bool) {
    for i in blocks.len { let b .= blocks[i];
        let l: i64 = b.loop_id;
        var v: i64 = b.phis;
        while v != 0 { ready[v] = ready_phi(i, v, again) as! i32; v = ins[v].next; }
        v = b.first;
        while v != 0 {
            let x .= ins[v];
            let listed = x.op == CALL || x.op == CALLI || x.op == WIDE; // b and c are not values
            ready[v] = (max(known(x.a, l), if listed { 0 } else { max(known(x.b, l), known(x.c, l)) }) + latency(x.op)) as! i32;
            v = x.next;
        }
    }
}
fn append(b: i64, v: i64) {
    let x .= blocks[b];
    ins[v].next = 0;
    if x.last == 0 { x.first = v as! u32; } else { ins[x.last].next = v as! u32; }
    x.last = v as! u32;
}
recursive fn gather(v: i64) {
    for k in 2 {
        let o: i64 = if k == 0 { ins[v].a } else { ins[v].b };
        if inner[o] && ins[o].op == ins[v].op { gather(o); nodes.push(o as! u32); } else { parts.push(o as! u32); }
    }
}
fn order_sums() {
    let n = ins.len;
    inner.clear(); inner.resize(n, false);
    var any: i64 = 0;
    for v in n {
        let x .= ins[v];
        if !sums(x.op) { continue; }
        for k in 2 {
            let o: i64 = if k == 0 { x.a } else { x.b };
            if ins[o].op == x.op && uses[o] == 1 && ins[o].bb == x.bb { inner[o] = true; any += 1; }
        }
    }
    // It pays in loops, and in long rows of sums.
    if any == 0 || (loops.len == 1 && any < 8) { return; }
    ready.clear(); ready.resize(n, 0);
    times(false);
    // Round after round, so that what depends on the round before gets later than what only counts.
    if loops.len > 1 { for _ in 6 { times(true); } }
    for i in blocks.len { let b .= blocks[i];
        let l: i64 = b.loop_id;
        var v: i64 = b.first;
        blocks[i].first = 0; blocks[i].last = 0;
        while v != 0 {
            let next: i64 = ins[v].next;
            if !inner[v] {
                if sums(ins[v].op) && (inner[ins[v].a] || inner[ins[v].b]) { rebuild(i, l, v); }
                append(i, v);
            }
            v = next;
        }
    }
}
fn rebuild(b: i64, l: i64, root: i64) {
    parts.clear(); nodes.clear();
    gather(root);
    // Few parts, so moving each to its place is fast.
    for i in 1..parts.len {
        let p = parts[i]; let t = known(p, l);
        var j = i;
        while j > 0 && i - j < 12 && known(parts[j - 1], l) > t { parts[j] = parts[j - 1]; j -= 1; }
        parts[j] = p;
    }
    if ins[parts[0]].op == CONST { let t = parts[0]; parts[0] = parts[1]; parts[1] = t; }
    let op: i64 = ins[root].op;
    let most: i64 = if op == 0x6a || op == 0x73 { 32 } else { 64 };
    var sum: i64 = parts[0];
    for i in nodes.len + 1 {
        let v: i64 = if i < nodes.len { nodes[i] } else { root };
        let x .= ins[v]; let o: i64 = parts[i + 1];
        let wide = max(ins[sum].bits, ins[o].bits) as i64;
        x.a = sum as! u32; x.b = o as! u32;
        if v != root { x.bits = min(most, if op == 0x73 || op == 0x85 { wide } else { wide + 1 }) as! u8; }
        ready[v] = (max(known(sum, l), known(o, l)) + 1) as! i32;
        if v != root { append(b, v); }
        sum = v;
    }
}

// Where paths meet only to branch on a value that is known on some of them, as
// for `a && b`, each path branches by itself. The block between stays for the
// allocator, but has no code.
fn split_branches() {
    vias.clear(); vias.push(Via { edge: 0, rest: 0 });
    var b = blocks.len;
    while b > 1 {
        b -= 1;
        let x = blocks[b];
        let phi: i64 = x.cond;
        if x.term != BR || ins[phi].op != PHI || ins[phi].bb != b || uses[phi] != 1 || x.first != 0 || x.edges == 0 { continue; }
        var e: i64 = x.edges; var constant = false; var jumps = true;
        while e != 0 {
            if blocks[edges[e].from].term != JMP { jumps = false; }
            if is_const(phi_ops[ins[phi].imm + edges[e].idx]) { constant = true; }
            e = edges[e].next;
        }
        if !constant || !jumps { continue; }
        e = x.edges;
        uses[phi] = 0;
        blocks[b].cond = 0; blocks[b].preds = 0;
        blocks[edges[x.e0].to].preds -= 1; blocks[edges[x.e1].to].preds -= 1;
        while e != 0 {
            let v: i64 = phi_ops[ins[phi].imm + edges[e].idx];
            let a .= blocks[edges[e].from];
            a.via = vias.len as! u32;
            vias.push(Via { edge: e as! u32, rest: x.via });
            if is_const(v) { a.e0 = if ins[v].imm != 0 { x.e0 } else { x.e1 }; blocks[edges[a.e0].to].preds += 1; }
            else { a.term = BR as! u8; a.cond = v as! u32; a.e0 = x.e0; a.e1 = x.e1; blocks[edges[x.e0].to].preds += 1; blocks[edges[x.e1].to].preds += 1; }
            e = edges[e].next;
        }
    }
}

// Two paths that only choose a value become one that picks it: without a jump
// nothing can be guessed wrong.
fn join_choices() {
    for j in blocks.len {
        let to .= blocks[j];
        if to.preds != 2 || to.cold || to.phis == 0 || loops[to.loop_id].header == j { continue; }
        var phi: i64 = 0; var v: i64 = to.phis; var n: i64 = 0;
        while v != 0 { if uses[v] > 0 { phi = v; n += 1; } v = ins[v].next; }
        if n != 1 || is_float(phi) || (to.cond == phi && uses[phi] == 1 && to.first == 0) { continue; } // the last is for split_branches
        // The block with the branch, and the edges on its two ways.
        let x: i64 = to.edges; let y: i64 = edges[x].next;
        if y == 0 || edges[y].next != 0 { continue; }
        let b = chooser(x); let b2 = chooser(y);
        if b < 0 || b != b2 { continue; }
        let from .= blocks[b];
        if from.term != BR || from.via != 0 || from.loop_id != to.loop_id || edges[from.e0].to == edges[from.e1].to { continue; }
        let c .= ins[from.cond];
        // Tests in several parts need several jumps.
        if (c.op >= 0x5b && c.op <= 0x66) || c.op == THREW || ((c.op == 0x71 || c.op == 0x72) && ins[c.a].bits <= 1 && ins[c.b].bits <= 1) { continue; }
        let first = if edges[from.e0].to == j { from.e0 == x } else { edges[from.e0].to == edges[x].from };
        let p .= ins[phi];
        let t = phi_ops[p.imm + edges[if first { x } else { y }].idx]; let f = phi_ops[p.imm + edges[if first { y } else { x }].idx];
        if to.phis == phi { to.phis = p.next; } else { v = to.phis; while ins[v].next != phi { v = ins[v].next; } ins[v].next = p.next; }
        p.op = SELECT as! u16; p.a = t; p.b = f; p.c = from.cond; p.imm = 0; p.bb = b as! u32;
        for e in [x, y] {
            let m: i64 = edges[e].from;
            if m == b { continue; }
            v = blocks[m].first;
            while v != 0 { let next: i64 = ins[v].next; ins[v].bb = b as! u32; append(b, v); v = next; }
            blocks[m].first = 0; blocks[m].preds = 0;
        }
        append(b, phi);
        edges[x].from = b as! u32; edges[x].next = 0;
        from.term = JMP as! u8; from.cond = 0; from.e0 = x as! u32; from.e1 = 0;
        to.preds = 1;
    }
}
fn cheap(v: i64) -> bool {
    let op: i64 = ins[v].op;
    return !is_float(v) && (op == 0x6a || op == 0x6b || (op >= 0x71 && op <= 0x76) || op == 0x7c || op == 0x7d || (op >= 0x83 && op <= 0x88) || op == 0xa7 || op == 0xac || op == 0xad);
}
// Where an edge comes from, before a block that does little.
fn chooser(e: i64) -> i64 {
    let b: i64 = edges[e].from; let x .= blocks[b];
    if x.term == BR { return b; }
    if x.term != JMP || x.phis != 0 || x.preds != 1 || x.via != 0 { return -1; }
    // One or two steps cost less than a wrong guess.
    var v: i64 = x.first;
    for _ in 2 { if v == 0 { break; } if !cheap(v) { return -1; } v = ins[v].next; }
    if v != 0 { return -1; }
    return x.idom;
}

// Where a loop computes base + i * size in each round, a value of its own goes
// along with i instead, by the size of a step.
fn count_along() {
    if loops.len == 1 { return; }
    let n = ins.len;
    for v in n {
        if ins[v].op != 0x7c || uses[v] == 0 { continue; }
        for k in 2 {
            let m: i64 = if k == 0 { ins[v].a } else { ins[v].b };
            if (ins[m].op == 0x7e || (ins[m].op == 0x86 && ins[ins[m].b].imm > 3)) && is_const(ins[m].b) && along(v, m, if k == 0 { ins[v].b } else { ins[v].a }) { break; }
        }
    }
}
fn along(v: i64, m: i64, base: i64) -> bool {
    let i: i64 = ins[m].a; let head: i64 = ins[i].bb; let l: i64 = blocks[head].loop_id;
    if ins[i].op != PHI || l == 0 || loops[l].header != head || uses[m] > 2 || !(is_const(base) || ins[base].bb < head) { return false; }
    let size = if ins[m].op == 0x86 { 1 << ins[ins[m].b].imm } else { ins[ins[m].b].imm };
    let first = ins[i].imm; let count: i64 = blocks[head].preds;
    var e: i64 = loops[l].edges;
    for j in 1..count {
        let q: i64 = phi_ops[first + j];
        if q != i && (ins[q].op != 0x7c || ins[q].a != i || !is_const(ins[q].b)) { return false; }
        // Only what every round computes.
        var b: i64 = edges[e].from;
        for _ in 64 { if b <= ins[v].bb { break; } b = blocks[b].idom; }
        if b != ins[v].bb { return false; }
        e = edges[e].next;
    }
    // From here on v is the value that goes along.
    let w .= blocks[ins[v].bb];
    if w.first == v { w.first = ins[v].next; if w.last == v { w.last = 0; } }
    else {
        var x: i64 = w.first;
        while ins[x].next != v { x = ins[x].next; }
        ins[x].next = ins[v].next;
        if w.last == v { w.last = x as! u32; }
    }
    let pre: i64 = loops[l].pre;
    let start = made(pre, 0x7c, made(pre, 0x7e, phi_ops[first], number(size)), base);
    uses[m] -= 1; uses[base] -= 1; uses[start] += 1;
    let x .= ins[v];
    x.op = PHI as! u16; x.a = start as! u32; x.b = 0; x.bits = 64; x.bb = head as! u32; x.next = 0; x.imm = phi_ops.len;
    ins[blocks[head].last_phi].next = v as! u32; blocks[head].last_phi = v as! u32;
    phi_ops.push(start as! u32);
    for j in 1..count {
        let q: i64 = phi_ops[first + j];
        var next = v;
        if q != i {
            var same: i64 = 1;
            while phi_ops[first + same] != q { same += 1; }
            if same < j { next = phi_ops[ins[v].imm + same]; }
            else {
                let step = number(ins[ins[q].b].imm * size);
                uses[v] += 1; uses[step] += 1;
                next = mk(0x7c, I64, 64, v, step, 0, 0, ins[q].bb);
                let b .= blocks[ins[q].bb];
                ins[next].next = ins[q].next; ins[q].next = next as! u32;
                if b.last == q { b.last = next as! u32; }
            }
        }
        uses[next] += 1;
        phi_ops.push(next as! u32);
    }
    return true;
}
fn number(v: i64) -> i64 { return gvn_find(CONST, I64, 64, 0, 0, 0, v); }
// A value at the end of a block, or the constant it is.
fn made(b: i64, op: i64, x: i64, y: i64) -> i64 {
    if is_const(x) && is_const(y) { return number(if op == 0x7c { ins[x].imm + ins[y].imm } else { ins[x].imm * ins[y].imm }); }
    if (is_const(x) && ins[x].imm == 0) { return if op == 0x7c { y } else { x }; }
    uses[x] += 1; uses[y] += 1;
    let v = mk(op, I64, 64, x, y, 0, 0, b);
    append(b, v);
    return v;
}
