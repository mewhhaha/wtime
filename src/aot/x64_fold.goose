namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_tidy;

// Symbolic evaluation of a decoded body. Each 64-bit integer is a base value
// plus a constant, so the length of a view cut from another view is known even
// when its position is not. The pass
// 1. replaces an expression by its constant, or by a local that holds it,
// 2. drops a check that repeats an earlier one or cannot fail,
// 3. keeps only the arm of an `if` that a known condition selects.
// Loads and stores are never removed.

const FOLD_CONST: u16 = 1;  // imm
const FOLD_OFFSET: u16 = 2; // a + imm
const FOLD_SCALE: u16 = 3;  // a * imm
const FOLD_UNKNOWN: i8 = -1;

struct FoldValue { imm: u64 = 0, a: i32 = -1, b: i32 = -1, next: i32 = -1, holder: i32 = -1, op: u16 = 0, known: i8 = FOLD_UNKNOWN }
struct FoldFact { value: i64 = -1, truth: bool = false }
// The code from start to the next value is pure, apart from local.set and
// local.tee, which `writes` tells. start is -1 for any other code.
struct FoldEntry { value: i64 = -1, start: i64 = -1, writes: bool = false }
struct FoldScope { writes: i64 = 0, facts: i64 = 0, condition: i64 = -1, effects: i64 = 0, joined: bool = true }
struct FoldGlobal { index: u32 = 0, value: i64 = -1 }
root struct FoldState {
    values: FoldValue[>..] = [],
    heads: i32[>..] = [],
    locals: i64[>..] = [],
    stack: FoldEntry[>..] = [],
    scopes: FoldScope[>..] = [],
    writes: i64[>..] = [],
    facts: i64[>..] = [],
    pending: FoldFact[>..] = [],
    keeps: bool[>..] = [],
    globals: FoldGlobal[>..] = [],
    effects: i64 = 0, // calls and writes that may change a global
}

fn fold_fresh(t: FoldState&) -> i64 { t.values.push(FoldValue {}); return t.values.len - 1; }
fn fold_node(t: FoldState&, op: u16, a: i64, b: i64, imm: u64) -> i64 {
    var h: u64 = ((a + 1) as u64 ^ (op as u64) << 48) * 0x9E3779B97F4A7C15 ^ (((b + 1) as u64) + imm) * 0xC2B2AE3D27D4EB4F;
    h ^= h >> 32;
    let slot = (h & ((t.heads.len - 1) as u64)) as i64;
    let first = t.heads[slot];
    var at = first as i64;
    while at >= 0 {
        if t.values[at].op == op && t.values[at].a == a && t.values[at].b == b && t.values[at].imm == imm { return at; }
        at = t.values[at].next;
    }
    t.values.push(FoldValue { imm: imm, a: a as! i32, b: b as! i32, next: first, op: op });
    t.heads[slot] = (t.values.len - 1) as! i32;
    return t.values.len - 1;
}
fn fold_const(t: FoldState&, imm: u64) -> i64 { return fold_node(t, FOLD_CONST, -1, -1, imm); }
// The base of a value, -1 for a constant, and what is added to it.
fn fold_split(t: const FoldState&, v: i64) -> i64, u64 {
    let x = t.values[v];
    if x.op == FOLD_CONST { return -1, x.imm; }
    if x.op == FOLD_OFFSET { return x.a, x.imm; }
    return v, 0;
}
fn fold_offset(t: FoldState&, base: i64, imm: u64) -> i64 {
    if base < 0 { return fold_const(t, imm); }
    if imm == 0 { return base; }
    return fold_node(t, FOLD_OFFSET, base, -1, imm);
}
fn fold_add(t: FoldState&, l: i64, r: i64) -> i64 {
    let lb, lk = fold_split(t, l);
    let rb, rk = fold_split(t, r);
    if lb < 0 { return fold_offset(t, rb, lk + rk); }
    if rb < 0 { return fold_offset(t, lb, lk + rk); }
    let sum = fold_node(t, 0x7C, min(lb, rb), max(lb, rb), 0);
    return fold_offset(t, sum, lk + rk);
}
fn fold_scale(t: FoldState&, v: i64, by: u64) -> i64 {
    let base, add = fold_split(t, v);
    if base < 0 || by == 0 { return fold_const(t, add * by); }
    if by == 1 { return v; }
    let scaled = fold_node(t, FOLD_SCALE, base, -1, by);
    return fold_offset(t, scaled, add * by);
}
fn fold_sub(t: FoldState&, l: i64, r: i64) -> i64 {
    let lb, lk = fold_split(t, l);
    let rb, rk = fold_split(t, r);
    let k = lk - rk;
    if rb < 0 { return fold_offset(t, lb, k); }
    if lb == rb { return fold_const(t, k); }
    if lb >= 0 {
        let x = t.values[lb];
        let y = t.values[rb];
        if x.op == 0x7C && x.a == rb { return fold_offset(t, x.b, k); }
        if x.op == 0x7C && x.b == rb { return fold_offset(t, x.a, k); }
        if x.op == FOLD_SCALE && y.op == FOLD_SCALE && x.imm == y.imm {
            let p = t.values[x.a];
            var rest: i64 = -1;
            if p.op == 0x7C && p.a == y.a { rest = p.b; }
            else if p.op == 0x7C && p.b == y.a { rest = p.a; }
            if rest >= 0 {
                let scaled = fold_scale(t, rest, x.imm);
                let sb, sk = fold_split(t, scaled);
                return fold_offset(t, sb, sk + k);
            }
        }
    }
    let left = fold_offset(t, lb, 0);
    let diff = fold_node(t, 0x7D, left, rb, 0);
    return fold_offset(t, diff, k);
}
// Compare constants. `op` is the i64 form.
fn fold_compare(op: u16, l: u64, r: u64) -> bool {
    let a = l as! i64;
    let b = r as! i64;
    match op {
        0x51 => { return l == r; }, 0x52 => { return l != r; },
        0x53 => { return a < b; }, 0x54 => { return l < r; }, 0x55 => { return a > b; }, 0x56 => { return l > r; },
        0x57 => { return a <= b; }, 0x58 => { return l <= r; }, 0x59 => { return a >= b; }, _ => { return l >= r; },
    }
}
fn fold_is_truth(t: const FoldState&, v: i64) -> bool {
    let x = t.values[v];
    return x.op >= 0x45 && x.op <= 0x66 || x.op == FOLD_CONST && x.imm <= 1;
}
// What a value is known to be here: 0, 1 or FOLD_UNKNOWN.
fn fold_known(t: const FoldState&, v: i64) -> i8 {
    let x = t.values[v];
    if x.op == FOLD_CONST { return if x.imm == 0 { 0 } else { 1 }; }
    return x.known;
}
// Note that a value is zero or not zero until the scope ends.
fn fold_learn(t: FoldState&, value: i64, truth: bool) {
    // A fact about a whole condition also holds for its parts.
    t.pending.clear();
    t.pending.push(FoldFact { value: value, truth: truth });
    while t.pending.len > 0 {
        let fact = t.pending.pop();
        let x = t.values[fact.value];
        if x.op == FOLD_CONST || x.known != FOLD_UNKNOWN { continue; }
        t.values[fact.value].known = if fact.truth { 1 } else { 0 };
        t.facts.push(fact.value);
        if x.op == 0x45 || x.op == 0x50 { t.pending.push(FoldFact { value: x.a, truth: !fact.truth }); }
        else if x.op == 0x72 && !fact.truth || x.op == 0x71 && fact.truth && fold_is_truth(t, x.a) && fold_is_truth(t, x.b) {
            t.pending.push(FoldFact { value: x.b, truth: fact.truth });
            t.pending.push(FoldFact { value: x.a, truth: fact.truth });
        }
    }
}
fn fold_binary(t: FoldState&, op: u16, imm: u64, l: i64, r: i64) -> i64 {
    let x = t.values[l];
    let y = t.values[r];
    let consts = x.op == FOLD_CONST && y.op == FOLD_CONST;
    if op == 0x7C { return fold_add(t, l, r); }
    if op == 0x7D { return fold_sub(t, l, r); }
    if op == 0x7E {
        if y.op == FOLD_CONST { return fold_scale(t, l, y.imm); }
        if x.op == FOLD_CONST { return fold_scale(t, r, x.imm); }
        return fold_node(t, op, min(l, r), max(l, r), 0);
    }
    if op == 0x86 && y.op == FOLD_CONST { return fold_scale(t, l, (1 as u64) << (y.imm & 63)); }
    if op >= 0x51 && op <= 0x5A {
        if consts { return fold_const(t, if fold_compare(op, x.imm, y.imm) { 1 } else { 0 }); }
        if l == r { return fold_const(t, if fold_compare(op, 0, 0) { 1 } else { 0 }); }
    }
    if op >= 0x46 && op <= 0x4F {
        // Sign extension keeps both orders of 32-bit values.
        if consts {
            let a = ((x.imm as! u32) as! i32) as i64 as! u64;
            let b = ((y.imm as! u32) as! i32) as i64 as! u64;
            return fold_const(t, if fold_compare(op + 11, a, b) { 1 } else { 0 });
        }
        if l == r { return fold_const(t, if fold_compare(op + 11, 0, 0) { 1 } else { 0 }); }
    }
    if op == 0x72 || op == 0x71 {
        let lk = fold_known(t, l);
        let rk = fold_known(t, r);
        if op == 0x72 && lk == 0 { return r; }
        if op == 0x72 && rk == 0 { return l; }
        if op == 0x71 && (lk == 0 || rk == 0) { return fold_const(t, 0); }
        if op == 0x71 && lk == 1 && fold_is_truth(t, l) && fold_is_truth(t, r) { return r; }
        if op == 0x71 && rk == 1 && fold_is_truth(t, l) && fold_is_truth(t, r) { return l; }
    }
    return fold_node(t, op, l, r, imm);
}
fn fold_unary(t: FoldState&, op: u16, imm: u64, from: i64) -> i64 {
    let x = t.values[from];
    if op == 0x45 || op == 0x50 {
        let known = fold_known(t, from);
        if known != FOLD_UNKNOWN { return fold_const(t, if known == 0 { 1 } else { 0 }); }
    }
    if x.op == FOLD_CONST {
        if op == 0xA7 || op == 0xAD { return fold_const(t, x.imm & 0xFFFFFFFF); }
        if op == 0xAC { return fold_const(t, ((x.imm as! u32) as! i32) as i64 as! u64); }
    }
    return fold_node(t, op, from, -1, imm);
}
fn fold_take(t: FoldState&) -> FoldEntry {
    var e = if t.stack.len == 0 { FoldEntry {} } else { t.stack.pop() };
    if e.value < 0 { e.value = fold_fresh(t); }
    return e;
}
// Until a call or a write, a global keeps the value that was read.
fn fold_global(t: FoldState&, index: u32) -> i64 {
    for g in t.globals { if g.index == index { return g.value; } }
    let v = fold_fresh(t);
    t.globals.push(FoldGlobal { index: index, value: v });
    return v;
}
fn fold_effect(t: FoldState&) {
    t.effects += 1;
    t.globals.clear();
}
// A block that only its last instruction leaves for its end is straight code.
fn fold_target(t: FoldState&, depth: i64) {
    if depth < t.scopes.len { t.scopes[t.scopes.len - 1 - depth].joined = true; }
}
fn fold_leave(t: FoldState&, scope: FoldScope) {
    if t.effects != scope.effects { t.globals.clear(); }
    for k in scope.writes..t.writes.len { t.locals[t.writes[k]] = fold_fresh(t); }
    while t.facts.len > scope.facts { t.values[t.facts.pop()].known = FOLD_UNKNOWN; }
}
// A statement ends the ranges of the operands that wait below it.
fn fold_statement(t: FoldState&) { for k in 0..t.stack.len { t.stack[k].start = -1; } }

// Whether the instruction yields an i64, i32 or something else (0).
fn fold_kind(op: u16) -> i64 {
    if op >= 0x7C && op <= 0x8A || op == 0xAC || op == 0xAD || op >= 0x79 && op <= 0x7B || op == 0xFD1D { return 64; }
    if op >= 0x45 && op <= 0x5A || op >= 0x67 && op <= 0x78 || op == 0xA7 { return 32; }
    return 0;
}
// Whether the pass follows an instruction. The caller checks the whole body
// first, because the pass writes its result over the body.
inline fn fold_supports(op: u16) -> bool {
    return !(op == 0x1F || op == 0xD5 || op == 0xD6 || op >= 0xE0 && op <= 0xE6 || op >= 0xFB00 && op <= 0xFBFF || op == 0x08 || op == 0x0A);
}
inline fn fold_copy(m: wdec::Module&, out: i64&, from: i64) {
    if out != from { m.insns[out] = m.insns[from]; }
    out += 1;
}
// Write the next instruction of the result.
inline fn fold_emit(m: wdec::Module&, out: i64&, ins: wdec::Instruction) {
    m.insns[out] = ins;
    out += 1;
}
// Remove the code of a value, but keep what it writes to locals.
fn fold_drop(t: FoldState&, m: wdec::Module&, out: i64&, e: FoldEntry) {
    if !e.writes { out = e.start; return; }
    if t.stack.len > 0 { t.stack[t.stack.len - 1].writes = true; }
    // Walk backward. `keeps` tells for each value that is still to come,
    // the next one last, whether something needs it.
    t.keeps.clear();
    t.keeps.push(false);
    var to = out;
    var at = out;
    while at > e.start {
        at -= 1;
        let op = m.insns[at].opcode;
        let keep = op == 0x21 || t.keeps.pop();
        if op == 0x21 || op == 0x22 { t.keeps.push(true); }
        else if tidy_pure_binary(op) { t.keeps.push(keep); t.keeps.push(keep); }
        else if !tidy_pure_push(op) { t.keeps.push(keep); }
        if !keep && op != 0x22 { continue; }
        to -= 1;
        if to != at { m.insns[to] = m.insns[at]; }
        if !keep { m.insns[to].opcode = 0x21; }
    }
    at = e.start;
    for k in to..out { m.insns[at] = m.insns[k]; at += 1; }
    out = at;
}
// Put the result of an expression on the stack in its shortest form.
fn fold_result(t: FoldState&, m: wdec::Module&, out: i64&, value: i64, code: FoldEntry, op: u16, changed: bool&) {
    var v = value;
    let kind = fold_kind(op);
    let start = code.start;
    if start >= 0 && kind != 0 {
        let known = fold_known(t, v);
        if known == 0 || known == 1 && fold_is_truth(t, v) { v = fold_const(t, known as! u64); }
        let x = t.values[v];
        if x.op == FOLD_CONST {
            fold_drop(t, m, out, code);
            changed = true;
            if kind == 64 { fold_emit(m, out, wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: x.imm, .. }); }
            else { fold_emit(m, out, wdec::Instruction { opcode: 0x41, imm_kind: wdec::IMM_I32, a: x.imm as! u32, .. }); }
        } else if x.holder >= 0 && t.locals[x.holder] == v {
            fold_drop(t, m, out, code);
            changed = true;
            fold_emit(m, out, wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: x.holder as! u32, .. });
        }
    }
    t.stack.push(FoldEntry { value: v, start: start, writes: code.writes });
}
// The length of `if trap end` at ip, or 0. Goosew may first repeat a joined
// check in parts to name the right line: pure code and nested traps.
fn fold_trap_length(m: const wdec::Module&, ip: i64, end: i64) -> i64 {
    var depth = 0;
    for at in ip..min(end, ip + 200) {
        let ins = m.insns[at];
        let op = ins.opcode;
        if op == 0x04 {
            if ins.imm_kind != wdec::IMM_BLOCK || (ins.u64_val as! i64) != -64 || depth == 2 { return 0; }
            depth += 1;
        } else if op == 0x00 {
            if at + 1 >= end || m.insns[at + 1].opcode != 0x0B { return 0; }
        } else if op == 0x0B {
            if m.insns[at - 1].opcode != 0x00 { return 0; }
            depth -= 1;
            if depth == 0 { return at + 1 - ip; }
        } else if op == 0x10 {
            if at + 1 >= end || m.insns[at + 1].opcode != 0x00 { return 0; }
        } else if op != 0x20 && op != 0x41 && op != 0x42 && !tidy_pure_unary(op, false) && !tidy_pure_binary(op) { return 0; }
    }
    return 0;
}
// The `else` at depth zero, or the `end`, that follows ip.
fn fold_arm_end(m: const wdec::Module&, ip: i64, end: i64) -> i64 {
    var depth = 0;
    for at in ip..end {
        let op = m.insns[at].opcode;
        if op == 0x02 || op == 0x03 || op == 0x04 { depth += 1; }
        else if depth == 0 && (op == 0x05 || op == 0x0B) { return at; }
        else if op == 0x0B { depth -= 1; }
    }
    return end;
}

fn x64_fold_body(m: wdec::Module&, bi: i64, t: FoldState&) -> bool {
    let body = m.bodies[bi];
    let params = m.subtypes[m.functions[bi]].len1;
    let type_start = m.subtypes[m.functions[bi]].start1;
    let locals = params + body.locals_len;
    let start = body.insns_start;
    let end = start + body.insns_len;
    if body.insns_len < 8 || locals > 10000 || body.insns_len > 200000 { return false; }
    t.values.clear(); t.locals.clear(); t.stack.clear(); t.scopes.clear(); t.writes.clear(); t.facts.clear();
    t.globals.clear(); t.effects = 0;
    var slots: i64 = 64;
    while slots < body.insns_len && slots < 16384 { slots *= 2; }
    t.heads.clear(); t.heads.resize(slots, -1);
    // Arms that a known condition removes: skip from `else` to the matching end.
    var skips: i64[>..] = [];
    for l in 0..locals {
        let v = fold_fresh(t);
        t.values[v].holder = l as! i32;
        t.locals.push(v);
    }
    // The result is never longer than what was read, so it replaces the body.
    var out = start;
    var changed = false;
    var ip = start;
    while ip < end {
        let op = m.insns[ip].opcode;
        let index = m.insns[ip].a;
        let at = out;
        if op == 0x20 {
            let v = t.locals[index];
            let x = t.values[v];
            fold_copy(m, out, ip);
            if x.op != FOLD_CONST && x.holder >= 0 && x.holder != (index as i64) && t.locals[x.holder] == v {
                m.insns[at].a = x.holder as! u32;
                changed = true;
            } else if x.op == FOLD_CONST && x.imm + 0x80000000 <= 0xFFFFFFFF {
                let l = index as i64;
                let kind = if l < params { m.val_types[type_start + l].kind } else { m.local_types[body.locals_start + l - params].kind };
                if kind == wtype::ValKind.I64 { m.insns[at] = wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: x.imm, .. }; changed = true; }
                else if kind == wtype::ValKind.I32 { m.insns[at] = wdec::Instruction { opcode: 0x41, imm_kind: wdec::IMM_I32, a: x.imm as! u32, .. }; changed = true; }
            }
            t.stack.push(FoldEntry { value: v, start: at });
        } else if op == 0x21 || op == 0x22 {
            let e = fold_take(t);
            if e.start < 0 { fold_statement(t); }
            else if op == 0x21 && t.stack.len > 0 { t.stack[t.stack.len - 1].writes = true; }
            let l = index as i64;
            t.locals[l] = e.value;
            t.writes.push(l);
            let holder = t.values[e.value].holder;
            if holder < 0 || t.locals[holder] != e.value { t.values[e.value].holder = l as! i32; }
            fold_copy(m, out, ip);
            if op == 0x22 { t.stack.push(FoldEntry { value: e.value, start: e.start, writes: true }); }
        } else if op == 0x41 || op == 0x42 {
            fold_copy(m, out, ip);
            t.stack.push(FoldEntry { value: fold_const(t, if op == 0x41 { (index as u64) } else { m.insns[ip].u64_val }), start: at });
        } else if tidy_pure_push(op) {
            fold_copy(m, out, ip);
            t.stack.push(FoldEntry { value: if op == 0x23 { fold_global(t, index) } else { fold_fresh(t) }, start: at });
        } else if tidy_pure_unary(op, false) {
            let e = fold_take(t);
            fold_copy(m, out, ip);
            fold_result(t, m, out, fold_unary(t, op, index as u64, e.value), e, op, changed);
        } else if tidy_pure_binary(op) {
            let r = fold_take(t);
            let l = fold_take(t);
            fold_copy(m, out, ip);
            let code = FoldEntry { start: if r.start < 0 { -1 } else { l.start }, writes: l.writes || r.writes, .. };
            fold_result(t, m, out, fold_binary(t, op, index as u64, l.value, r.value), code, op, changed);
        } else if op >= 0x28 && op <= 0x35 {
            let _ = fold_take(t);
            fold_copy(m, out, ip);
            t.stack.push(FoldEntry { value: fold_fresh(t) });
        } else if op >= 0x36 && op <= 0x3E || op == 0x24 || op == 0x1A {
            let _ = fold_take(t);
            if op >= 0x36 && op <= 0x3E { let _ = fold_take(t); }
            if op == 0x24 { fold_effect(t); }
            fold_statement(t);
            fold_copy(m, out, ip);
        } else if op == 0x04 {
            let e = fold_take(t);
            let known = fold_known(t, e.value);
            let trap = fold_trap_length(m, ip, end);
            if trap > 0 {
                if known == 0 && e.start >= 0 {
                    fold_drop(t, m, out, e);
                    changed = true;
                } else {
                    for k in 0..trap { fold_copy(m, out, ip + k); }
                    fold_statement(t);
                    fold_learn(t, e.value, false);
                }
                ip += trap;
                continue;
            }
            if known != FOLD_UNKNOWN && e.start >= 0 {
                // Keep the arm in a block, so branches to its end still work.
                fold_drop(t, m, out, e);
                changed = true;
                let other = fold_arm_end(m, ip + 1, end);
                let has_else = other < end && m.insns[other].opcode == 0x05;
                if known == 0 && !has_else { ip = other + 1; continue; }
                fold_copy(m, out, ip);
                m.insns[out - 1].opcode = 0x02;
                t.stack.clear();
                t.scopes.push(FoldScope { writes: t.writes.len, facts: t.facts.len, effects: t.effects });
                if known == 0 { ip = other + 1; continue; }
                if has_else { skips.push(other); }
                ip += 1;
                continue;
            }
            t.stack.clear();
            t.scopes.push(FoldScope { writes: t.writes.len, facts: t.facts.len, effects: t.effects, condition: e.value });
            fold_learn(t, e.value, true);
            fold_copy(m, out, ip);
        } else if op == 0x02 || op == 0x03 {
            t.stack.clear();
            var effects = false;
            if op == 0x03 {
                var depth = 0;
                let first = t.values.len;
                for k in ip + 1..end {
                    let o = m.insns[k].opcode;
                    if o == 0x02 || o == 0x03 || o == 0x04 || o == 0x1F { depth += 1; }
                    else if o == 0x0B { if depth == 0 { break; } depth -= 1; }
                    else if o >= 0x10 && o <= 0x15 || o == 0x24 { effects = true; }
                    else if o == 0x21 || o == 0x22 {
                        let l = m.insns[k].a as i64;
                        if t.locals[l] >= first { continue; }
                        let v = fold_fresh(t);
                        t.values[v].holder = l as! i32;
                        t.locals[l] = v;
                    }
                }
            }
            if effects { fold_effect(t); }
            t.scopes.push(FoldScope { writes: t.writes.len, facts: t.facts.len, effects: t.effects, joined: op == 0x03 });
            fold_copy(m, out, ip);
        } else if op == 0x05 && skips.len > 0 && skips[skips.len - 1] == ip {
            let _ = skips.pop();
            ip = fold_arm_end(m, ip + 1, end);
            continue;
        } else if op == 0x05 || op == 0x0B {
            t.stack.clear();
            fold_copy(m, out, ip);
            if t.scopes.len > 0 {
                let scope = t.scopes[t.scopes.len - 1];
                if scope.joined { fold_leave(t, scope); }
                if op == 0x0B { let _ = t.scopes.pop(); }
                else if scope.condition >= 0 { fold_learn(t, scope.condition, false); }
            }
        } else if op == 0x0D {
            let e = fold_take(t);
            if fold_known(t, e.value) == 0 && e.start >= 0 {
                fold_drop(t, m, out, e);
                changed = true;
                ip += 1;
                continue;
            }
            fold_statement(t);
            fold_target(t, index as i64);
            fold_learn(t, e.value, false);
            fold_copy(m, out, ip);
        } else if op == 0x01 {
            fold_copy(m, out, ip);
        } else {
            t.stack.clear();
            if op >= 0x10 && op <= 0x15 { fold_effect(t); }
            else if op == 0x0C && !(index == 0 && ip + 1 < end && m.insns[ip + 1].opcode == 0x0B) { fold_target(t, index as i64); }
            else if op == 0x0E { for k in 0..t.scopes.len { t.scopes[k].joined = true; } }
            fold_copy(m, out, ip);
        }
        ip += 1;
    }
    if !changed { return false; }
    m.bodies[bi].insns_len = out - start;
    return true;
}

struct FoldFrame { base: i64 = 0, params: i64 = 0, results: i64 = 0, label: i64 = 0 }

// How many values an instruction takes and leaves, for the instructions that
// `fold_restore_needed` knows. ok is false for any other.
fn fold_stack_effect(m: const wdec::Module&, ins: const wdec::Instruction&) -> i64, i64, bool {
    let op = ins.opcode;
    if op == 0x01 { return 0, 0, true; }
    if op == 0x10 || op == 0x11 {
        var ty = ins.a;
        if op == 0x10 {
            let t, ok = wdec::mod_func_type_idx(m, ins.a);
            if !ok { return 0, 0, false; }
            ty = t;
        }
        if (ty as i64) >= m.subtypes.len { return 0, 0, false; }
        let st = m.subtypes[ty];
        return st.len1 + (if op == 0x11 { 1 } else { 0 }), st.len2, true;
    }
    if op == 0x1A { return 1, 0, true; }
    if op == 0x1B || op == 0x1C { return 3, 1, true; }
    if op == 0x20 || op == 0x23 || op == 0x3F || op >= 0x41 && op <= 0x44 || op == 0xFD0C { return 0, 1, true; }
    if op == 0x21 || op == 0x24 { return 1, 0, true; }
    if op == 0x22 || op >= 0x28 && op <= 0x35 || op == 0x40 || op == 0xFD00 { return 1, 1, true; }
    if op >= 0x36 && op <= 0x3E || op == 0xFD0B { return 2, 0, true; }
    if op == 0x45 || op == 0x50 || op >= 0x67 && op <= 0x69 || op >= 0x79 && op <= 0x7B
        || op >= 0x8B && op <= 0x91 || op >= 0x99 && op <= 0x9F || op >= 0xA7 && op <= 0xC4 || op >= 0xFC00 && op <= 0xFC07 {
        return 1, 1, true;
    }
    if op >= 0x46 && op <= 0x4F || op >= 0x51 && op <= 0x66 || op >= 0x6A && op <= 0x78
        || op >= 0x7C && op <= 0x8A || op >= 0x92 && op <= 0x98 || op >= 0xA0 && op <= 0xA6 {
        return 2, 1, true;
    }
    if op == 0xFC0A || op == 0xFC0B { return 3, 0, true; }
    // Splats and lane reads, then lane writes.
    if op >= 0xFD0F && op <= 0xFD14 || op == 0xFD15 || op == 0xFD16 || op == 0xFD18 || op == 0xFD19
        || op == 0xFD1B || op == 0xFD1D || op == 0xFD1F || op == 0xFD21 {
        return 1, 1, true;
    }
    if op == 0xFD17 || op == 0xFD1A || op == 0xFD1C || op == 0xFD1E || op == 0xFD20 || op == 0xFD22 { return 2, 1, true; }
    return 0, 0, false;
}

// Whether a branch can leave values on the stack below the ones its label
// takes. The validator answers this for the body as it was read; folding and
// inlining often remove those branches. True when unsure.
fn fold_restore_needed(m: const wdec::Module&, bi: i64) -> bool {
    let body = m.bodies[bi];
    let start = body.insns_start;
    let end = start + body.insns_len;
    var frames: FoldFrame[>..] = [];
    let fty = m.subtypes[m.functions[bi]];
    frames.push(FoldFrame { results: fty.len2, label: fty.len2 });
    var h: i64 = 0;
    var dead = false;
    var skipped: i64 = 0;
    for ip in start..end {
        if frames.len == 0 { return true; }
        let ins = m.insns[ip];
        let op = ins.opcode;
        let opens = op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F;
        if dead && (skipped > 0 || op != 0x0B && op != 0x05) {
            // Code out of reach has no part in this, with its own blocks.
            if opens { skipped += 1; } else if op == 0x0B { skipped -= 1; }
            continue;
        }
        if opens {
            if op == 0x04 { h -= 1; }
            var p: i64 = 0;
            var r: i64 = 0;
            // A caught exception always sets the stack height itself.
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE || op == 0x1F && ins.aux == 1 { r = 1; }
            else if ins.imm_kind != wdec::IMM_BLOCK && op != 0x1F { return true; }
            else {
                let bt = ins.u64_val as! i64;
                if bt >= 0 {
                    if bt >= m.subtypes.len { return true; }
                    p = m.subtypes[bt].len1;
                    r = m.subtypes[bt].len2;
                } else if bt != -64 { r = 1; }
            }
            if h < p { return true; }
            frames.push(FoldFrame { base: h - p, params: p, results: r, label: if op == 0x03 { p } else { r } });
        } else if op == 0x05 || op == 0x0B {
            if frames.len == 0 { return true; }
            let f = frames[frames.len - 1];
            if !dead && h != f.base + f.results { return true; }
            dead = false;
            if op == 0x05 { h = f.base + f.params; }
            else { let _ = frames.pop(); h = f.base + f.results; }
        } else if op == 0x00 || op == 0x08 || op == 0x0A || op == 0x0F || op == 0x12 || op == 0x13 {
            // A throw or a tail call leaves the frame, as a return does.
            dead = true;
        } else if op == 0x0C || op == 0x0D {
            if op == 0x0D { h -= 1; }
            let d = ins.a as i64;
            if d >= frames.len { return true; }
            let f = frames[frames.len - 1 - d];
            if h - f.label != f.base { return true; }
            if op == 0x0C { dead = true; }
        } else if op == 0x0E {
            h -= 1;
            var ds: i64[>..] = [ins.b as i64];
            for ti in wdec::pool_start(ins)..wdec::pool_start(ins) + wdec::pool_len(ins) { ds.push(m.u32_pool[ti] as i64); }
            for d in ds {
                if d >= frames.len { return true; }
                let f = frames[frames.len - 1 - d];
                if h - f.label != f.base { return true; }
            }
            dead = true;
        } else {
            let pops, pushes, ok = fold_stack_effect(m, ins);
            if !ok { return true; }
            h -= pops;
            if h < frames[frames.len - 1].base { return true; }
            h += pushes;
        }
    }
    return frames.len != 0;
}
