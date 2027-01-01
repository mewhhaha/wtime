namespace waot;

import std;
import decode.module;
import aot.x64_ssa;
import aot.x64_ssa_bounds;
import aot.x64_counts;

// ---- Branches that the way to them decides ----
//
// Once the values are known, more branches are decided by where they are entered from than ssa_thread can see: a phi
// that is a constant on one way, or a comparison that a branch further up has made. Such a way gets copies of the
// blocks up to the branch and goes past it. This needs the values, but changes the graph, so they are found again after it.

const TURN_HOPS: i64 = 6;            // the most blocks that a way gets copies of
const TURN_SIZE: i64 = 40;           // and the most instructions in them
const TURN_ROUNDS: i64 = 4;          // a shorter way can decide another branch
const TURN_RARE: f64 = 4194304.0;    // a way is left alone if that many blocks ran for each time it did

struct SsaTurn {
    from: i64 = 0,
    to: i64 = 0,
    hops: i64 = 0,
    via: i64[TURN_HOPS] = [0; TURN_HOPS],
}

// The value v at the end of the block path[at], in terms of values at the end of the block that the path is entered
// from, or -1. ways has the predecessor through which each block is entered.
recursive fn ssa_through(s: Ssa&, p: i64, path: const i64[:], ways: const i64[:], from: i64, v: i64, depth: i64) -> i64 {
    let x = ssa_find(s, v);
    if ssa_is_const(s, x) { return x; }
    let y = s.values[x];
    var at = from;
    while at >= 0 && path[at] != y.bb as i64 { at -= 1; }
    if at < 0 { return x; }
    if y.op == SO_PHI {
        let arg = s.args[y.a + ways[at]];
        return if arg < 0 { -1 } else { ssa_through(s, p, path, ways, at - 1, arg, depth) };
    }
    if depth == 0 { return -1; }
    let compares = y.op >= 0x46 && y.op <= 0x4F || y.op >= 0x51 && y.op <= 0x5A;
    let k = y.op - (if y.op <= 0x78 { 0x6A } else { 0x7C });
    let binary = (y.op >= 0x6A && y.op <= 0x78 || y.op >= 0x7C && y.op <= 0x8A) && !(k >= 3 && k <= 6);
    if compares || binary {
        let a = ssa_through(s, p, path, ways, at, y.a as i64, depth - 1);
        if a < 0 { return -1; }
        let b = ssa_through(s, p, path, ways, at, y.b as i64, depth - 1);
        if b < 0 { return -1; }
        return if compares { ssa_compare(s, y.op, a, b) } else { ssa_binary(s, y.op, a, b) };
    }
    if y.op == 0xA7 || y.op == 0xAC || y.op == 0xAD {
        let a = ssa_through(s, p, path, ways, at, y.a as i64, depth - 1);
        if a < 0 { return -1; }
        if y.op == 0xA7 { return ssa_wrap(s, a); }
        if ssa_is_const(s, a) {
            let n = s.values[a].imm as! u32;
            return ssa_const(s, if y.op == 0xAC { ((n as! i32) as i64) as! u64 } else { n as u64 });
        }
        return -1;
    }
    if y.op == SO_SELECT {
        let c = ssa_through(s, p, path, ways, at, y.c as i64, depth - 1);
        if c < 0 || !ssa_is_const(s, c) { return -1; }
        return ssa_through(s, p, path, ways, at, if s.values[c].imm & 0xFFFFFFFF != 0 { y.a as i64 } else { y.b as i64 }, depth - 1);
    }
    return -1;
}

// Which predecessor of b is p, or -1.
fn ssa_way(s: const Ssa&, p: i64, b: i64) -> i64 {
    for k in 0..s.blocks[b].preds { if s.pred_pool[s.blocks[b].pred + k] == p { return k; } }
    return -1;
}

// Follows the way from p, which ends with a jump, to a branch that is decided then.
fn ssa_find_turn(s: Ssa&, m: const wdec::Module&, p: i64, turn: SsaTurn&) -> bool {
    var path: i64[TURN_HOPS] = [0; TURN_HOPS];
    var ways: i64[TURN_HOPS] = [0; TURN_HOPS];
    var n: i64 = 0;
    var size: i64 = 0;
    var last = p;
    var b = s.blocks[p].s0;
    while n < TURN_HOPS {
        if b == p || s.blocks[b].body_len > 0 || n == 0 && s.blocks[b].preds < 2 { return false; }
        for k in 0..n { if path[k] == b { return false; } }
        size += ssa_size(s, m, b, TURN_SIZE, true);
        if size > TURN_SIZE { return false; }
        path[n] = b;
        ways[n] = ssa_way(s, last, b);
        if ways[n] < 0 { return false; }
        n += 1;
        let term = s.blocks[b].term;
        if term == SO_JUMP { last = b; b = s.blocks[b].s0; continue; }
        if term != SO_BRANCH && term != SO_TABLE { return false; }
        s.current = p;
        var c = ssa_through(s, p, path[..n], ways[..n], n - 1, s.blocks[b].cond, 4);
        if c < 0 { return false; }
        c = ssa_low(s, c);
        if term == SO_BRANCH { s.steps = SSA_RECALL; c = ssa_recall(s, p, c); }
        if !ssa_is_const(s, c) { return false; }
        let x = s.values[c].imm & 0xFFFFFFFF;
        turn.from = p;
        turn.hops = n;
        turn.via = path;
        if term == SO_BRANCH { turn.to = if x != 0 { s.blocks[b].s0 } else { s.blocks[b].s1 }; }
        else { turn.to = s.table_pool[s.blocks[b].table + min(x, (s.blocks[b].table_len - 1) as! u64) as! i64]; }
        return true;
    }
    return false;
}

// Leads the ways of a function past the branches that they decide. graph has the blocks as they were before they got
// values, and s gets the changed ones. False if there was nothing to do.
fn ssa_turn(s: Ssa&, m: const wdec::Module&, graph: SsaBlock[>..]&) -> bool {
    var turns: SsaTurn[>..] = [];
    for i in 0..s.order.len {
        let p = s.order[i];
        let x = s.blocks[p];
        if !x.reached || x.term != SO_JUMP { continue; }
        if x.count * TURN_RARE < x64_count_total { continue; }
        var turn = SsaTurn {};
        if ssa_find_turn(s, m, p, turn) { turns.push(turn); }
    }
    if turns.len == 0 { return false; }
    var done: i64[>..] = [];
    for b in s.order {
        // A branch that turned out to have one way.
        if graph[b].term != SO_JUMP && s.blocks[b].term == SO_JUMP { done.push(b); done.push(s.blocks[b].s0); }
    }
    s.blocks.clear();
    for g in graph {
        s.blocks.push(SsaBlock { first: g.first, last: g.last, term: g.term, s0: g.s0, s1: g.s1, table: g.table, table_len: g.table_len, h: g.h, moved: g.moved,
                                 out: g.out, loop_start: g.loop_start, inside: g.inside, count: g.count, share: g.share, .. });
    }
    var k: i64 = 0;
    while k < done.len {
        s.blocks[done[k]].term = SO_JUMP;
        s.blocks[done[k]].s0 = done[k + 1];
        s.blocks[done[k]].s1 = -1;
        k += 2;
    }
    var dirty: bool[>..] = [];
    dirty.resize(s.blocks.len, false);
    for t in turns {
        var ok = true;
        for h in 0..t.hops { if dirty[t.via[h]] { ok = false; } }
        if !ok { continue; }
        dirty[t.from] = true;
        for h in 0..t.hops {
            let b = t.via[h];
            ssa_bypass(s, t.from, b, if h < t.hops - 1 || s.blocks[b].term != SO_BRANCH { -1 } else if s.blocks[b].s0 == t.to { 0 } else { 1 });
            ssa_append(s, t.from, b);
        }
        s.blocks[t.from].term = SO_JUMP;
        s.blocks[t.from].s0 = t.to;
        s.blocks[t.from].s1 = -1;
    }
    return true;
}
