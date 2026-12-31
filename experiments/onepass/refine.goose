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
