namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_vreg;

// Structural cleanup of a decoded body before code generation. Compilers that
// inline leave `block ... br 0 end` around former calls, results nobody reads
// and trap calls in a shape the cold-path matcher does not know:
// 1. A block without other branches to it is opened up.
// 2. `block cond br_if 0 trap end` becomes `cond eqz if trap end`.
// 3. A value stored to a dead local is not computed. Memory loads count as
//    pure only for trusted memory64 (--unsafe-no-memory-checks).

const TIDY_KEEP: u8 = 0;
const TIDY_OPEN: u8 = 1;
const TIDY_TRAP: u8 = 2;

struct TidyBlock { start: i64 = 0, branches: i64 = 0, straight: bool = true, condition: i64 = -1 }
struct TidyFrame { kind: u16 = 0, base: i64 = 0 }

fn tidy_pure_push(op: u16) -> bool {
    return op == 0x20 || op == 0x23 || op == 0x3F || (op >= 0x41 && op <= 0x44) || op == 0xFD0C;
}
fn tidy_pure_unary(op: u16, loads: bool) -> bool {
    return op == 0x45 || op == 0x50 || (op >= 0x67 && op <= 0x69) || (op >= 0x79 && op <= 0x7B)
        || op == 0xA7 || op == 0xAC || op == 0xAD || (op >= 0xBC && op <= 0xC4)
        || op == 0xFD1D || op == 0xFD12 || (loads && ((op >= 0x28 && op <= 0x35) || op == 0xFD00));
}
fn tidy_pure_binary(op: u16) -> bool {
    return (op >= 0x46 && op <= 0x4F) || (op >= 0x51 && op <= 0x5A) || (op >= 0x6A && op <= 0x6C)
        || (op >= 0x71 && op <= 0x78) || (op >= 0x7C && op <= 0x7E) || (op >= 0x83 && op <= 0x8A) || op == 0xFD1E;
}
// Remove the producers of the last operand from the end of `out`, or drop what
// is left. `vector` tells whether the operand is a v128, which a drop has to
// know because it takes two stack slots.
fn tidy_drop(out: wdec::Instruction[>..]&, floor: i64, loads: bool, vector: bool) {
    var count: i64 = 1;
    // One bit for each operand still to remove, the top one lowest.
    var vectors: u64 = if vector { 1 } else { 0 };
    while count > 0 && count < 64 {
        if out.len <= floor { break; }
        let op = out[out.len - 1].opcode;
        if tidy_pure_push(op) { let _ = out.pop(); count -= 1; vectors >>= 1; continue; }
        if op == 0x22 { out[out.len - 1].opcode = 0x21; count -= 1; vectors >>= 1; continue; }
        if tidy_pure_unary(op, loads) {
            let _ = out.pop();
            vectors = (vectors & ~(1 as u64)) | (if op == 0xFD1D { 1 } else { 0 });
            continue;
        }
        if tidy_pure_binary(op) {
            // Only i64x2.replace_lane takes a vector, below its scalar.
            let _ = out.pop();
            count += 1;
            vectors = ((vectors >> 1) << 2) | (if op == 0xFD1E { 2 } else { 0 });
            continue;
        }
        break;
    }
    for k in 0..count {
        out.push(wdec::Instruction { opcode: 0x1A, imm_kind: wdec::IMM_NONE, aux: ((vectors >> (k as u64)) & 1) as! u8, .. });
    }
}
fn tidy_vector_local(m: const wdec::Module&, bi: i64, l: i64) -> bool {
    let ty = m.subtypes[m.functions[bi]];
    let kind = if l < ty.len1 { m.val_types[ty.start1 + l].kind } else { m.local_types[m.bodies[bi].locals_start + l - ty.len1].kind };
    return kind == wtype::ValKind.V128;
}
fn tidy_negated(op: u16) -> u16 {
    // Integer comparisons come in complementary pairs, eq/ne first.
    match op {
        0x46 => { return 0x47; }, 0x47 => { return 0x46; }, 0x48 => { return 0x4E; }, 0x49 => { return 0x4F; },
        0x4A => { return 0x4C; }, 0x4B => { return 0x4D; }, 0x4C => { return 0x4A; }, 0x4D => { return 0x4B; },
        0x4E => { return 0x48; }, 0x4F => { return 0x49; },
        0x51 => { return 0x52; }, 0x52 => { return 0x51; }, 0x53 => { return 0x59; }, 0x54 => { return 0x5A; },
        0x55 => { return 0x57; }, 0x56 => { return 0x58; }, 0x57 => { return 0x55; }, 0x58 => { return 0x56; },
        0x59 => { return 0x53; }, 0x5A => { return 0x54; },
        _ => { return 0; },
    }
}

// Mark local writes whose value is never read. False if the body has control
// flow this pass does not follow.
fn tidy_dead_writes(m: const wdec::Module&, start: i64, end: i64, locals: i64, dead: bool[>..]&) -> bool {
    let words = (locals + 63) / 64;
    dead.clear();
    dead.resize(end - start, false);
    var live: u64[>..] = [];
    live.resize(words, 0);
    var frames: TidyFrame[>..] = [];
    // Per frame: the set live at its branch target, then the set after an else.
    var sets: u64[>..] = [];
    // Reads inside each loop that can see a value from before it, found by a
    // forward scan. A write directly in the loop body covers all later reads.
    var loop_reads: u64[>..] = [];
    var loop_writes: u64[>..] = [];
    var loop_ids: i64[>..] = [];
    var open: i64[>..] = [];
    // The loop that a given `end` closes, -1 for other blocks.
    var closing: i32[>..] = [];
    closing.resize(end - start, -1);
    for ip in start..end {
        let op = m.insns[ip].opcode;
        if op == 0x02 || op == 0x04 { open.push(-1); }
        else if op == 0x03 {
            open.push(loop_ids.len);
            loop_ids.push(ip);
            for _ in 0..words { loop_reads.push(0); loop_writes.push(0); }
        } else if op == 0x0B { if open.len > 0 { closing[ip - start] = open.pop() as! i32; } }
        else if op == 0x20 {
            let l = m.insns[ip].a as i64;
            let bit = (1 as u64) << ((l & 63) as u64);
            var k = open.len - 1;
            while k >= 0 {
                let id = open[k];
                if id >= 0 {
                    if (loop_writes[id * words + l / 64] & bit) != 0 { break; }
                    loop_reads[id * words + l / 64] |= bit;
                }
                k -= 1;
            }
        } else if (op == 0x21 || op == 0x22) && open.len > 0 && open[open.len - 1] >= 0 {
            let l = m.insns[ip].a as i64;
            loop_writes[open[open.len - 1] * words + l / 64] |= (1 as u64) << ((l & 63) as u64);
        } else if op == 0x1F || op == 0x08 || op == 0x0A || op == 0xD5 || op == 0xD6
            || (op >= 0xE0 && op <= 0xE6) || op >= 0xFB00 && op <= 0xFBFF { return false; }
    }
    var ip = end - 1;
    while ip >= start {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x20 {
            live[(ins.a as i64) / 64] |= (1 as u64) << ((ins.a & 63) as u64);
        } else if op == 0x21 || op == 0x22 {
            let w = (ins.a as i64) / 64;
            let bit = (1 as u64) << ((ins.a & 63) as u64);
            if (live[w] & bit) == 0 { dead[ip - start] = true; }
            live[w] &= ~bit;
        } else if op == 0x0B {
            let loop_id = closing[ip - start];
            let base = sets.len;
            // A back edge can still leave through any enclosing label.
            if loop_id >= 0 {
                for w in 0..words { loop_reads[loop_id * words + w] |= live[w]; }
                for f in frames { for w in 0..words { loop_reads[loop_id * words + w] |= sets[f.base + w]; } }
            }
            frames.push(TidyFrame { kind: if loop_id >= 0 { 0x03 } else { 0x02 }, base: base });
            for w in 0..words { sets.push(if loop_id >= 0 { loop_reads[loop_id * words + w] } else { live[w] }); }
            for w in 0..words { sets.push(live[w]); }
        } else if op == 0x05 {
            let f = frames[frames.len - 1];
            for w in 0..words { sets[f.base + words + w] = live[w]; live[w] = sets[f.base + w]; }
        } else if op == 0x04 {
            let f = frames.pop();
            // Without an else the second set is the one after the end.
            for w in 0..words { live[w] |= sets[f.base + words + w]; }
            sets.resize(f.base, 0);
        } else if op == 0x02 || op == 0x03 {
            let f = frames.pop();
            if op == 0x03 { for w in 0..words { live[w] |= sets[f.base + w]; } }
            sets.resize(f.base, 0);
        } else if op == 0x0C || op == 0x0D {
            let f = frames[frames.len - 1 - (ins.a as i64)];
            for w in 0..words { live[w] = sets[f.base + w] | (if op == 0x0D { live[w] } else { 0 }); }
        } else if op == 0x0E {
            for w in 0..words { live[w] = 0; }
            for k in 0..wdec::pool_len(ins) + 1 {
                let depth = if k == 0 { ins.b } else { m.u32_pool[wdec::pool_start(ins) + k - 1] };
                let f = frames[frames.len - 1 - (depth as i64)];
                for w in 0..words { live[w] |= sets[f.base + w]; }
            }
        } else if op == 0x0F || op == 0x00 || op == 0x12 || op == 0x13 || op == 0x15 {
            for w in 0..words { live[w] = 0; }
        }
        ip -= 1;
    }
    return true;
}

fn tidy_body(m: wdec::Module&, bi: i64, loads: bool, plan: u8[>..]&, dead: bool[>..]&, out: wdec::Instruction[>..]&) -> bool {
    let body = m.bodies[bi];
    if body.insns_len < 3 { return false; }
    let start = body.insns_start;
    let end = start + body.insns_len;
    let locals = m.subtypes[m.functions[bi]].len1 + body.locals_len;
    if locals > 2048 || !tidy_dead_writes(m, start, end, locals, dead) { return false; }
    // Plan the blocks. plan[] also marks the branches that go away.
    plan.clear();
    plan.resize(end - start, TIDY_KEEP);
    var tables = false;
    var changed = false;
    for d in dead { if d { changed = true; break; } }
    if !body.needs_stack_restore {
        var open: TidyBlock[>..] = [];
        for ip in start..end {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x02 || op == 0x03 || op == 0x04 {
                for k in 0..open.len { open[k].straight = false; }
                open.push(TidyBlock { start: ip });
            } else if op == 0x05 { open[open.len - 1].straight = false; }
            else if op == 0x0C || op == 0x0D {
                if (ins.a as i64) < open.len {
                    let at = open.len - 1 - (ins.a as i64);
                    open[at].branches += 1;
                    if op == 0x0D && ins.a == 0 && open[at].straight && open[at].condition < 0 { open[at].condition = ip; }
                    else if op == 0x0C && ins.a == 0 && ip + 1 < end && m.insns[ip + 1].opcode == 0x0B
                        && m.insns[open[at].start].opcode != 0x03 {
                        // Falling through reaches the same place.
                        plan[ip - start] = TIDY_OPEN;
                        open[at].branches -= 1;
                        changed = true;
                    }
                }
                for k in 0..open.len { if open[k].condition != ip { open[k].straight = false; } }
            } else if op == 0x0E {
                tables = true;
                for k in 0..open.len { open[k].branches += 1; open[k].straight = false; }
            } else if op == 0x0B && open.len > 0 {
                let b = open.pop();
                if m.insns[b.start].opcode != 0x02 { continue; }
                if b.branches == 0 {
                    plan[b.start - start] = TIDY_OPEN;
                    plan[ip - start] = TIDY_OPEN;
                    changed = true;
                } else if b.branches == 1 && b.condition >= 0 && m.insns[ip - 1].opcode == 0x00
                    && m.insns[b.start].imm_kind == wdec::IMM_BLOCK && (m.insns[b.start].u64_val as! i64) == -64
                    && (ip - b.condition == 3 && m.insns[ip - 2].opcode == 0x10
                        || ip - b.condition == 4 && m.insns[ip - 2].opcode == 0x10 && m.insns[ip - 3].opcode == 0x41
                        || ip - b.condition == 2) {
                    plan[b.start - start] = TIDY_TRAP;
                    plan[b.condition - start] = TIDY_TRAP;
                    changed = true;
                }
            }
        }
    }
    if !changed { return false; }
    out.clear();
    var shown: bool[>..] = []; // whether each open label is still there
    var floor = 0; // operands before the last control instruction stay
    for ip in start..end {
        var ins = m.insns[ip];
        let op = ins.opcode;
        let what = plan[ip - start];
        if op == 0x02 || op == 0x03 || op == 0x04 {
            shown.push(what == TIDY_KEEP);
            if what == TIDY_KEEP { out.push(ins); floor = out.len; }
            continue;
        }
        if op == 0x0B {
            if shown.len > 0 { let _ = shown.pop(); }
            if what == TIDY_KEEP { out.push(ins); floor = out.len; }
            continue;
        }
        if op == 0x0D && what == TIDY_TRAP {
            let last: u16 = if out.len > floor { out[out.len - 1].opcode } else { 0 };
            let negated = tidy_negated(last);
            if negated != 0 { out[out.len - 1].opcode = negated; }
            else if last == 0x45 { let _ = out.pop(); }
            else { out.push(wdec::Instruction { opcode: 0x45, imm_kind: wdec::IMM_NONE, .. }); }
            out.push(wdec::Instruction { opcode: 0x04, imm_kind: wdec::IMM_BLOCK, u64_val: (-64 as i64) as! u64, .. });
            shown[shown.len - 1] = true;
            floor = out.len;
            continue;
        }
        if op == 0x0C || op == 0x0D {
            if what != TIDY_KEEP { continue; }
            ins.a = tidy_depth(shown, ins.a);
            out.push(ins); floor = out.len;
            continue;
        }
        if op == 0x0E && tables {
            let first = m.u32_pool.len;
            let count = wdec::pool_len(ins);
            for k in 0..count { m.u32_pool.push(tidy_depth(shown, m.u32_pool[wdec::pool_start(ins) + k])); }
            wdec::set_pool(ins, first, count);
            ins.b = tidy_depth(shown, ins.b);
            out.push(ins); floor = out.len;
            continue;
        }
        if dead[ip - start] {
            if op == 0x21 { tidy_drop(out, floor, loads, tidy_vector_local(m, bi, ins.a as i64)); }
            continue;
        }
        if op == 0x1A { tidy_drop(out, floor, loads, ins.aux == 1); continue; }
        if loads && op >= 0x28 && op <= 0x35 && ins.b == 0 && out.len >= floor + 3 && out[out.len - 1].opcode == 0x7C
            && out[out.len - 2].opcode == 0x42 && out[out.len - 2].u64_val < 0x1000000 && ins.u64_val < 0x1000000 {
            ins.u64_val += out[out.len - 2].u64_val;
            out.resize(out.len - 2, wdec::Instruction {});
        }
        out.push(ins);
        if op == 0x05 || op == 0x0F || op == 0x00 { floor = out.len; }
    }
    m.bodies[bi].insns_len = out.len;
    if out.len <= end - start {
        for k in 0..out.len { m.insns[start + k] = out[k]; }
    } else {
        m.bodies[bi].insns_start = m.insns.len;
        m.insns.append(out);
    }
    return true;
}
fn tidy_depth(shown: const bool[:], depth: u32) -> u32 {
    var result: u32 = 0;
    for k in 0..depth as i64 {
        let at = shown.len - 1 - k;
        if at < 0 || shown[at] { result += 1; }
    }
    return result;
}

// Local value numbering. An address computation or load that a dominating copy
// already produced, with nothing in between that could change it, becomes a
// read of a new local. Under --unsafe-no-memory-checks a constant added to an
// address also moves into the access.
struct TidyValue { op: u16 = 0, weight: i64 = 0, a: i64 = -1, b: i64 = -1, imm: u64 = 0, next: i64 = -1, seen: i64 = -1 }
struct TidyEntry { value: i64 = -1, start: i64 = -1 }
struct TidyUse { start: i64 = 0, end: i64 = 0, value: i64 = 0, seen: i64 = 0, add: u64 = 0 }
struct TidyScope { writes: i64 = 0, added: i64 = 0, looping: bool = false }
root struct TidyValues {
    values: TidyValue[>..] = [],
    heads: i64[>..] = [],
    locals: i64[>..] = [],
    stack: TidyEntry[>..] = [],
    uses: TidyUse[>..] = [],
    scopes: TidyScope[>..] = [],
    writes: i64[>..] = [],
    added: i64[>..] = [],
    slot: i64[>..] = [],
    covered: bool[>..] = [],
}
fn tidy_fresh(t: TidyValues&) -> i64 { t.values.push(TidyValue {}); return t.values.len - 1; }
fn tidy_value(t: TidyValues&, op: u16, a: i64, b: i64, imm: u64, weight: i64) -> i64 {
    var h: u64 = (op as u64) * 0x9E3779B97F4A7C15 ^ ((a + 1) as u64) * 0xC2B2AE3D27D4EB4F ^ ((b + 1) as u64) * 0x165667B19E3779F9 ^ imm * 0xD6E8FEB86659FD93;
    h ^= h >> 32;
    let slot = (h & ((t.heads.len - 1) as u64)) as i64;
    var at = t.heads[slot];
    while at >= 0 {
        let v = t.values[at];
        if v.op == op && v.a == a && v.b == b && v.imm == imm { return at; }
        at = v.next;
    }
    t.values.push(TidyValue { op: op, a: a, b: b, imm: imm, weight: weight, next: t.heads[slot] });
    t.heads[slot] = t.values.len - 1;
    return t.values.len - 1;
}
fn tidy_take(t: TidyValues&) -> TidyEntry {
    if t.stack.len == 0 { return TidyEntry {}; }
    return t.stack.pop();
}
fn tidy_value_of(t: TidyValues&, e: TidyEntry) -> i64 { return if e.value >= 0 { e.value } else { tidy_fresh(t) }; }
fn tidy_weight(t: const TidyValues&, value: i64) -> i64 { return if value >= 0 { t.values[value].weight } else { 0 }; }
fn tidy_forget_writes(t: TidyValues&, from: i64) {
    for k in from..t.writes.len { t.locals[t.writes[k]] = tidy_fresh(t); }
}
fn tidy_leave(t: TidyValues&, scope: TidyScope) {
    tidy_forget_writes(t, scope.writes);
    while t.added.len > scope.added { t.values[t.added.pop()].seen = -1; }
}
// Either note the first computation of a value or plan its reuse.
fn tidy_offer(t: TidyValues&, value: i64, start: i64, ip: i64) {
    if t.values[value].weight < 4 { return; }
    let seen = t.values[value].seen;
    if seen < 0 {
        t.values[value].seen = ip;
        t.added.push(value);
        return;
    }
    if start < 0 { return; }
    while t.uses.len > 0 && t.uses[t.uses.len - 1].start >= start { let _ = t.uses.pop(); }
    t.uses.push(TidyUse { start: start, end: ip, value: value, seen: seen });
}
fn tidy_values(m: wdec::Module&, bi: i64, loads: bool, t: TidyValues&, out: wdec::Instruction[>..]&) -> bool {
    let body = m.bodies[bi];
    let params = m.subtypes[m.functions[bi]].len1;
    let locals = params + body.locals_len;
    let start = body.insns_start;
    let end = start + body.insns_len;
    if body.insns_len < 8 || locals > 1500 || body.insns_len > 200000 { return false; }
    t.values.clear(); t.locals.clear(); t.stack.clear(); t.uses.clear(); t.scopes.clear(); t.writes.clear(); t.added.clear();
    t.heads.clear(); t.heads.resize(4096, -1);
    for _ in 0..locals { t.locals.push(tidy_fresh(t)); }
    var memory: u64 = 0;
    var globals: u64 = 0;
    for ip in start..end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x21 || op == 0x24 || op == 0x1A || op == 0x0D || op >= 0x36 && op <= 0x3E {
            // Operands waiting below a statement no longer have a range of their own.
            for k in 0..t.stack.len { t.stack[k].start = -1; }
        }
        if op == 0x20 { t.stack.push(TidyEntry { value: t.locals[ins.a], start: ip }); }
        else if op == 0x21 || op == 0x22 {
            var e = tidy_take(t);
            e.value = tidy_value_of(t, e);
            t.locals[ins.a] = e.value;
            t.writes.push(ins.a as i64);
            if op == 0x22 { t.stack.push(TidyEntry { value: e.value }); }
        } else if op == 0x41 || op == 0x42 {
            let imm = if op == 0x41 { (ins.a as u64) } else { ins.u64_val };
            let weight: i64 = if imm + 0x80000000 > 0xFFFFFFFF { 1 } else { 0 };
            t.stack.push(TidyEntry { value: tidy_value(t, op, -1, -1, imm, weight), start: ip });
        } else if op == 0x23 {
            t.stack.push(TidyEntry { value: tidy_value(t, op, ins.a as i64, -1, globals, 0), start: ip });
        } else if op == 0x24 { let _ = tidy_take(t); globals += 1; }
        else if op == 0x1A { let _ = tidy_take(t); }
        else if op == 0x01 {}
        else if op >= 0x28 && op <= 0x35 && ins.b == 0 {
            let e = tidy_take(t);
            var address = tidy_value_of(t, e);
            var offset = ins.u64_val;
            let v = t.values[address];
            // An address held in a local that only adds a constant to one computed earlier.
            if loads && v.op == 0x7C && e.start == ip - 1 && m.insns[ip - 1].opcode == 0x20 && t.values[v.b].op == 0x42 {
                let more = t.values[v.b].imm;
                if more < 0x1000000 && offset < 0x1000000 {
                    offset += more; address = v.a;
                    if t.values[address].seen >= 0 {
                        t.uses.push(TidyUse { start: ip - 1, end: ip - 1, value: address, seen: t.values[address].seen, add: more });
                    }
                }
            }
            let value = tidy_value(t, op, address, memory as! i64, offset, t.values[address].weight + 4);
            t.stack.push(TidyEntry { value: value, start: e.start });
            tidy_offer(t, value, e.start, ip);
        } else if op >= 0x36 && op <= 0x3E {
            let _ = tidy_take(t); let _ = tidy_take(t); memory += 1;
        } else if tidy_pure_unary(op, false) && op != 0xFD12 && op != 0xFD1D {
            let e = tidy_take(t);
            let from = tidy_value_of(t, e);
            let value = tidy_value(t, op, from, -1, 0, t.values[from].weight + 1);
            t.stack.push(TidyEntry { value: value, start: e.start });
        } else if tidy_pure_binary(op) && op != 0xFD1E {
            let r = tidy_take(t);
            let l = tidy_take(t);
            let right = tidy_value_of(t, r);
            let left = tidy_value_of(t, l);
            var weight = t.values[left].weight + t.values[right].weight + 1;
            if op == 0x7E || op == 0x6C { weight += 1; }
            let value = tidy_value(t, op, left, right, 0, weight);
            let from = if l.start >= 0 && r.start >= 0 { l.start } else { -1 };
            t.stack.push(TidyEntry { value: value, start: from });
            if op == 0x7C || op == 0x7E || op == 0x6A || op == 0x6C { tidy_offer(t, value, from, ip); }
        } else if op == 0x02 || op == 0x03 || op == 0x04 {
            t.stack.clear();
            t.scopes.push(TidyScope { writes: t.writes.len, added: t.added.len, looping: op == 0x03 });
            if op == 0x03 {
                memory += 1; globals += 1;
                var depth = 0;
                for at in ip + 1..end {
                    let o = m.insns[at].opcode;
                    if o == 0x02 || o == 0x03 || o == 0x04 || o == 0x1F { depth += 1; }
                    else if o == 0x0B { if depth == 0 { break; } depth -= 1; }
                    else if o == 0x21 || o == 0x22 { t.locals[m.insns[at].a] = tidy_fresh(t); }
                }
            }
        } else if op == 0x05 || op == 0x0B {
            t.stack.clear();
            memory += 1; globals += 1;
            if t.scopes.len > 0 {
                let scope = t.scopes[t.scopes.len - 1];
                tidy_leave(t, scope);
                if op == 0x0B { let _ = t.scopes.pop(); }
            }
        } else if op == 0x0D { let _ = tidy_take(t); }
        else if op == 0x1F || op == 0xD5 || op == 0xD6 || op >= 0xE0 && op <= 0xE6 { return false; }
        else {
            t.stack.clear();
            memory += 1; globals += 1;
        }
    }
    if t.uses.len == 0 { return false; }
    // A first computation inside a reused range would disappear with it.
    t.covered.clear(); t.covered.resize(end - start, false);
    for u in t.uses { for ip in u.start..u.end + 1 { t.covered[ip - start] = true; } }
    t.slot.clear(); t.slot.resize(end - start, -1);
    var count = 0;
    for u in t.uses {
        if count >= 48 { break; }
        let at = u.seen - start;
        if t.covered[at] || t.slot[at] >= 0 { continue; }
        t.slot[at] = locals + count; count += 1;
    }
    if count == 0 { return false; }
    let first_local = m.local_types.len;
    for l in 0..body.locals_len { m.local_types.push(m.local_types[body.locals_start + l]); }
    m.local_types.resize(first_local + body.locals_len + count, wtype::ValType {});
    out.clear();
    var next = 0;
    var ip = start;
    while ip < end {
        while next < t.uses.len && t.uses[next].start < ip { next += 1; }
        if next < t.uses.len && t.uses[next].start == ip {
            let u = t.uses[next];
            next += 1;
            let slot = t.slot[u.seen - start];
            if slot >= 0 {
                out.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: slot as u32, .. });
                ip = u.end + 1;
                if u.add != 0 {
                    var access = m.insns[ip];
                    access.u64_val += u.add;
                    out.push(access);
                    if t.slot[ip - start] >= 0 { tidy_keep_value(m, out, first_local, params, t.slot[ip - start], access.opcode); }
                    ip += 1;
                }
                continue;
            }
        }
        out.push(m.insns[ip]);
        if t.slot[ip - start] >= 0 { tidy_keep_value(m, out, first_local, params, t.slot[ip - start], m.insns[ip].opcode); }
        ip += 1;
    }
    m.bodies[bi].locals_start = first_local;
    m.bodies[bi].locals_len = body.locals_len + count;
    m.bodies[bi].insns_len = out.len;
    if out.len <= end - start { for k in 0..out.len { m.insns[start + k] = out[k]; } }
    else { m.bodies[bi].insns_start = m.insns.len; m.insns.append(out); }
    return true;
}
fn tidy_keep_value(m: wdec::Module&, out: wdec::Instruction[>..]&, first: i64, params: i64, slot: i64, op: u16) {
    out.push(wdec::Instruction { opcode: 0x22, imm_kind: wdec::IMM_INDEX, a: slot as u32, .. });
    let kind = if op == 0x2A { wtype::ValKind.F32 } else if op == 0x2B { wtype::ValKind.F64 }
        else if op == 0x28 || op >= 0x2C && op <= 0x2F || op == 0x6A || op == 0x6C { wtype::ValKind.I32 }
        else { wtype::ValKind.I64 };
    m.local_types[first + slot - params] = wtype::ValType { kind: kind, .. };
}

fn x64_value_module(m: wdec::Module&, loads: bool) -> bool {
    var t = TidyValues {};
    var out: wdec::Instruction[>..] = [];
    var changed = false;
    for bi in 0..m.bodies.len {
        if tidy_values(m, bi, loads, t, out) { changed = true; }
    }
    return changed;
}

fn x64_tidy_module(m: wdec::Module&, loads: bool) -> bool {
    var plan: u8[>..] = [];
    var dead: bool[>..] = [];
    var out: wdec::Instruction[>..] = [];
    var changed = false;
    for bi in 0..m.bodies.len {
        if tidy_body(m, bi, loads, plan, dead, out) { changed = true; }
    }
    return changed;
}
