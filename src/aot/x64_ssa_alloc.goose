namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_ssa;
import aot.x64_ssa_simd;

// Register allocation for x64_ssa.goose. ssa_lower chooses the machine
// instructions and what each needs, and ssa_allocate assigns registers by a
// linear scan over intervals that can be split: a value may be in one register
// in one part of the function and in another, or in its stack slot, elsewhere.
//
// Instruction i has the positions 4i (reads), 4i + 1 (registers it changes
// besides its results) and 4i + 2 (results).

const SSA_VOLATILE: u32 = 0x887;      // RAX, RCX, RDX, RDI, R11
const SSA_PRESERVED: u32 = 0x768;     // RBX, RBP, RSI, R8, R9, R10
// Programs often have R14 as well, and those with a memory of 32 bits R13. A library has both, and its calls do not
// preserve RSI and R10.
const SSA_LIBRARY_VOLATILE: u32 = 0xCC7;
const SSA_LIBRARY_PRESERVED: u32 = 0x6328;
const SSA_SIX_VOLATILE: u32 = 0x8C7;       // RAX, RCX, RDX, RSI, RDI, R11 (6 volatile)
const SSA_SIX_PRESERVED: u32 = 0x2728;     // RBX, RBP, R8, R9, R10, R13 (6 preserved)
const SSA_CALLEE: u8 = 6;              // RSI has the place in the table for a call through it: no argument goes there
const SSA_KEPT: u32 = 0x6028;         // what functions with a stack entry preserve: RBX, RBP, R13, R14
const SSA_PICK: u8[13] = [0, 1, 2, 7, 11, 6, 3, 5, 8, 9, 10, 13, 14];
const SSA_RESULTS: u8[7] = [0, 2, 1, 7, 11, 6, 10];
const SSA_WIDE_ARGS: u8[7] = [7, 2, 1, 0, 11, 6, 10]; // RDI, RDX, RCX, RAX, R11, RSI, R10
const SSA_VECTORS: i64 = 8;            // parameters in XMM0 to XMM7. The other generator takes functions with up to 4
const SSA_XMM_COUNT: i64 = 12;        // XMM12 to XMM15 are reserved for SO_COPY, SO_CLEAR, and move scratch
const SSA_XMM_ALL: u16 = 0x0FFF;      // bitmask of XMM0..XMM11

const LOC_XMM: i64 = 16;
const LOC_SLOT: i64 = 1000;           // + value: its stack slot
const LOC_OUT: i64 = 1 << 30;         // + offset from RSP: call arguments and results
const LOC_BACK: i64 = LOC_OUT + (1 << 28); // + offset in the caller's stack: results that do not fit into registers
const LOC_NONE: i64 = -1;

const USE_ANY: u8 = 0;
const USE_REG: u8 = 1;

const SSA_MAX_ENTRIES: i64 = 128;      // places where a function can make its frame

struct SsaInstr {
    op: u16 = 0,           // 0 for one that became part of another
    value: i32 = -1,
    bb: i32 = 0,
    uses: i32 = 0,
    uses_len: i32 = 0,
    defs: i32 = 0,
    defs_len: i32 = 0,
    clobber: u32 = 0,
    xmm: u16 = 0,          // bitmask of XMM0..XMM10 changed by this instruction
    tail: i32 = -1,        // of SO_RET, the function to jump to
}

struct SsaUse { value: i32 = -1, kind: u8 = 0, late: bool = false, fixed: i32 = -1 }
struct SsaDef { value: i32 = -1, early: bool = false, fixed: i32 = -1 }

struct SsaSpan { lo: i32 = 0, hi: i32 = 0, next: i32 = -1 }
struct SsaPoint { pos: i32 = 0, kind: u8 = 0, next: i32 = -1 }

// A part of the life of a value with one place.
struct SsaInterval {
    value: i32 = -1,
    reg: i32 = -1,         // -1 for the stack slot
    span: i32 = -1,
    point: i32 = -1,
    start: i32 = 0,
    end: i32 = 0,
    next: i32 = -1,        // the next part of the value
    at: i32 = -1,          // the span that the scan has reached
}

struct SsaMove {
    pos: i64 = 0,
    from: i64 = 0,
    to: i64 = 0,
    value: i64 = -1,       // whose type the source has
    result: i64 = -1,      // whose type the destination has
    freq: f64 = 0.0,
}

fn ssa_operands(s: const Ssa&, v: i64, out: i64[3]&) -> i64 {
    let x = s.values[v];
    let op = x.op;
    if op == SO_CONST || op == SO_PARAM || op == SO_PHI || op == SO_CALL || op == SO_RECORD || op == 0x23 || op == 0x3F { return 0; }
    var n: i64 = 0;
    if x.a >= 0 { out[n] = x.a; n += 1; }
    if op == SO_RESULT || op == SO_MOVI || ssa_loads(op) { return n; }
    if x.b >= 0 && !ssa_stores(op) && !ssa_lane_loads(op) { out[n] = x.b; n += 1; }
    if x.c >= 0 && op != SO_COPY && op != SO_CLEAR { out[n] = x.c; n += 1; }
    return n;
}

// Divisions, and the conversions that trap.
fn ssa_can_trap(op: u16) -> bool {
    return op >= 0x6D && op <= 0x70 || op >= 0x7F && op <= 0x82 || op >= 0xA8 && op <= 0xAB || op >= 0xAE && op <= 0xB1;
}

// Whether a value is a parameter that comes on the stack.
fn ssa_on_stack(s: const Ssa&, v: i64) -> bool { return s.values[v].op == SO_PARAM && s.places[s.values[v].imm as! i64] < 0; }

fn ssa_need(s: Ssa&, v: i64) {
    s.values[v].uses += 1;
    if !s.values[v].live { s.values[v].live = true; s.work.push(v); }
}

// Finds the values that matter and counts their uses.
fn ssa_mark(s: Ssa&) {
    s.work.clear();
    for b in s.order {
        if !s.blocks[b].reached { continue; }
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let v = s.list[i];
            let op = s.values[v].op;
            if op == SO_CALL || op == SO_CAS || op == SO_CHECK || op == SO_COPY || op == SO_CLEAR || op == 0x24 || op == 0x40 || ssa_stores(op) || op == 0xFC0A || op == 0xFC0B
                || ssa_can_trap(op) || s.guarded && (ssa_loads(op) || ssa_lane_loads(op)) {
                if !s.values[v].live { s.values[v].live = true; s.work.push(v); }
            }
        }
        let term = s.blocks[b].term;
        if term == SO_BRANCH || term == SO_TABLE {
            s.blocks[b].cond = ssa_find(s, s.blocks[b].cond);
            ssa_need(s, s.blocks[b].cond);
        } else if term == SO_RET {
            for k in 0..s.results {
                let at = s.blocks[b].cond + k;
                s.args[at] = ssa_find(s, s.args[at]);
                ssa_need(s, s.args[at]);
            }
        }
    }
    while s.work.len > 0 {
        let v = s.work[s.work.len - 1];
        s.work.pop();
        let x = s.values[v];
        if x.op == SO_PHI || x.op == SO_CALL {
            for k in 0..x.b {
                if x.op == SO_PHI {
                    let p = s.pred_pool[s.blocks[x.bb].pred + k];
                    if s.args[x.a + k] < 0 || !ssa_reaches(s, p, x.bb) { s.args[x.a + k] = -1; continue; }
                }
                let o = ssa_find(s, s.args[x.a + k]);
                s.args[x.a + k] = o;
                if x.op == SO_PHI { s.values[o].hint = v as! i32; }
                ssa_need(s, o);
            }
            continue;
        }
        var ops: i64[3] = [-1; 3];
        let n = ssa_operands(s, v, ops);
        if n > 0 && x.a >= 0 { s.values[v].a = ssa_find(s, x.a) as! i32; }
        if n > 0 && x.b >= 0 && !(ssa_loads(x.op) || ssa_stores(x.op) || ssa_lane_loads(x.op) || x.op == SO_RESULT) { s.values[v].b = ssa_find(s, x.b) as! i32; }
        if n > 0 && x.c >= 0 && x.op != SO_COPY && x.op != SO_CLEAR { s.values[v].c = ssa_find(s, x.c) as! i32; }
        for k in 0..n { ssa_need(s, ssa_find(s, ops[k])); }
    }
}

// Whether result k of a call can stay where it is as a result of this function.
fn ssa_passes(s: const Ssa&, m: const wdec::Module&, v: i64, call: i64, k: i64) -> bool {
    let x = s.values[v];
    if x.op != SO_RESULT || x.a != call || x.b != k { return false; }
    let to = ssa_kind(m.val_types[m.subtypes[m.functions[s.body]].start2 + k]);
    let ty = m.subtypes[wdec_func_type(m, s.values[call].imm as! u32)];
    let from = ssa_kind(m.val_types[ty.start2 + k]);
    // An i32 has zeros above it, which an i64 whose lower half is returned may not have.
    return from == to || from == 4 && to == ST_INT;
}

// Finds the blocks that end with a call whose results are those of the function. The call becomes a jump: the function
// that it goes to returns to the caller of this one. A call of itself stays one, and so do all calls in code that checks
// its stack, so that an endless recursion there ends with a trap.
fn ssa_find_tails(s: Ssa&, m: const wdec::Module&) {
    if s.stack_trap >= 0 || ssa_rest(s.results) > 0 { return; }
    let own = (m.imported_funcs as i64) + s.body;
    for b in s.order {
        s.blocks[b].tail = -1;
        if !s.blocks[b].reached { continue; }
        var ret = b;
        if s.blocks[b].term == SO_JUMP {
            ret = s.blocks[b].s0;
            if ret == b || s.blocks[ret].lo != s.blocks[ret].hi { continue; }
        }
        if s.blocks[ret].term != SO_RET { continue; }
        // Nothing but its results may come after the call.
        var call: i64 = -1;
        var i = s.blocks[b].hi - 1;
        while i >= s.blocks[b].lo {
            let v = s.list[i];
            let x = s.values[v];
            if x.live && x.op == SO_CALL { call = v; }
            if x.live && x.op != SO_RESULT && x.op != SO_CONST { break; }
            i -= 1;
        }
        if call < 0 { continue; }
        if s.values[call].scale == 1 { continue; }
        let f = s.values[call].imm as i64;
        if f == own || s.labels[f] < 0 { continue; }
        let ty = m.subtypes[wdec_func_type(m, f as! u32)];
        if ssa_width(m, ty.start1, ty.len1) > ty.len1 { continue; }
        let arg_limit = if f < s.wide_args.len && s.wide_args[f] { if s.six_abi { 6 } else { SSA_WIDE_ARGS.len } } else { VS_FAST_ARGS.len };
        if ty.len1 > arg_limit || ssa_rest(ty.len2) > 0 || ty.len2 < s.results { continue; }
        var passes = true;
        let way = if ret == b { -1 } else { ssa_pred_index(s, ret, b) };
        for k in 0..s.results {
            var v = s.args[s.blocks[ret].cond + k];
            if way >= 0 && s.values[v].op == SO_PHI && s.values[v].bb == ret { v = s.args[s.values[v].a + way]; }
            if v < 0 || !ssa_passes(s, m, v, call, k) { passes = false; break; }
        }
        if !passes { continue; }
        s.blocks[b].tail = call;
        for j in i..s.blocks[b].hi {
            let v = s.list[j];
            if s.values[v].op == SO_CALL || s.values[v].op == SO_RESULT && s.values[v].a == call { s.values[v].live = false; }
        }
        if ret == b { continue; }
        // The block returns by itself now.
        s.blocks[b].term = SO_RET;
        s.blocks[b].s0 = -1;
        var phi = s.blocks[ret].phis;
        while phi >= 0 {
            if s.values[phi].live && s.values[phi].same < 0 { s.args[s.values[phi].a + way] = -1; }
            phi = s.values[phi].next;
        }
        var left = false;
        for k in 0..s.blocks[ret].preds { if ssa_reaches(s, s.pred_pool[s.blocks[ret].pred + k], ret) { left = true; break; } }
        if !left { s.blocks[ret].reached = false; }
    }
}

inline fn ssa_defer_pred(s: const Ssa&, p: i64, best_freq: f64, best_not_rare: bool) -> bool {
    if best_not_rare && ssa_rare(s, p) { return true; }
    return best_freq > 0.0 && s.blocks[p].freq < best_freq * 0.25;
}

// Chooses the order of the blocks: a block follows one that goes to it where
// possible, loops stay together and rare blocks come last.
fn ssa_layout(s: Ssa&) {
    s.ra_layout.clear();
    s.work.clear();
    s.marks.clear();
    s.marks.resize(s.blocks.len, 0); // predecessors that are not placed yet
    var best_freq: f64[>..] = [];
    var best_not_rare: bool[>..] = [];
    best_freq.resize(s.blocks.len, 0.0);
    best_not_rare.resize(s.blocks.len, false);
    for b in s.order {
        if !s.blocks[b].reached { continue; }
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            if s.blocks[p].rpo < s.blocks[b].rpo && ssa_reaches(s, p, b) {
                if s.blocks[p].freq > best_freq[b] { best_freq[b] = s.blocks[p].freq; }
                if !ssa_rare(s, p) { best_not_rare[b] = true; }
            }
        }
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            if s.blocks[p].rpo < s.blocks[b].rpo && ssa_reaches(s, p, b) {
                if !ssa_defer_pred(s, p, best_freq[b], best_not_rare[b]) { s.marks[b] += 1; }
            }
        }
    }
    // First what runs often, of that the inner loops (hot body before cold side-paths), and of those what came last.
    s.ra_turns.clear();
    s.ra_turns.push(0);
    s.work.push(0);
    while s.work.len > 0 {
        let b = s.ra_turns[-s.work[0] & 0xFFFFFFFF];
        heap_pop(s.work);
        s.ra_layout.push(b);
        let n = ssa_succ_count(s, b);
        var hot = n - 1;
        for k in 0..n { if s.blocks[ssa_succ(s, b, k)].freq > s.blocks[ssa_succ(s, b, hot)].freq { hot = k; } }
        for j in 0..n {
            // The most likely successor last, so that it is taken first.
            let k = if j == n - 1 { hot } else if j >= hot { j + 1 } else { j };
            let t = ssa_succ(s, b, k);
            if s.blocks[t].rpo <= s.blocks[b].rpo { continue; }
            var again = false;
            for q in 0..j {
                let kq = if q == n - 1 { hot } else if q >= hot { q + 1 } else { q };
                if ssa_succ(s, b, kq) == t { again = true; }
            }
            if again { continue; }
            if ssa_defer_pred(s, b, best_freq[t], best_not_rare[t]) { continue; }
            s.marks[t] -= 1;
            if s.marks[t] == 0 {
                let often: i64 = if ssa_rare(s, t) { 0 } else { 1 << 24 };
                let h = s.blocks[t].header;
                let dom = s.blocks[t].idom;
                let cold_side = (h >= 0 && s.blocks[t].freq < s.blocks[h].freq * 0.25)
                    || (dom >= 0 && s.blocks[t].freq < s.blocks[dom].freq * 0.15);
                let prio: i64 = often + s.blocks[t].depth * 2 + (if cold_side { 0 } else { 1 });
                heap_push(s.work, -(prio << 32 | s.ra_turns.len));
                s.ra_turns.push(t);
            }
        }
    }
}

// If the function can return without a call, puts the blocks that no call comes before first. ssa_part cuts the values
// there, so that those blocks can do without the registers that have to be saved.
fn ssa_calls_last(s: Ssa&) {
    s.ra_part = -1;
    s.marks.clear();
    s.marks.resize(s.blocks.len, 0);
    var own_call: bool[>..] = [];
    own_call.resize(s.blocks.len, false);
    s.work.clear();
    for b in s.ra_layout {
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let x = s.values[s.list[i]];
            if !x.live { continue; }
            let op = x.op;
            if op == SO_CALL && x.scale == 0 && (x.imm as i64) == s.cas_func { continue; }
            if op == SO_CALL || op == 0x40 || op == 0xFC0A || op == 0xFC0B {
                s.marks[b] = 1;
                own_call[b] = true;
                s.work.push(b);
                break;
            }
        }
    }
    if s.work.len == 0 {
        let entry = s.ra_layout[0];
        let entry_freq = s.blocks[entry].freq;
        if entry_freq <= 0.0 || s.ra_layout.len < 3 { return; }
        // Reverse BFS from hot blocks so cold suffixes (probe loops, slow branches) move
        // after s.ra_part while guaranteeing no edge goes from cold back to hot.
        s.marks[entry] = 2;
        s.work.push(entry);
        for b in s.ra_layout {
            if s.marks[b] == 0 && s.blocks[b].freq >= entry_freq * 0.35 {
                s.marks[b] = 2;
                s.work.push(b);
            }
        }
        while s.work.len > 0 {
            let t = s.work[s.work.len - 1];
            s.work.pop();
            for k in 0..s.blocks[t].preds {
                let p = s.pred_pool[s.blocks[t].pred + k];
                if s.marks[p] == 0 && ssa_reaches(s, p, t) {
                    s.marks[p] = 2;
                    s.work.push(p);
                }
            }
        }
        var any_cold = false;
        for b in s.ra_layout {
            if s.marks[b] == 2 { s.marks[b] = 0; }
            else { s.marks[b] = 1; any_cold = true; }
        }
        if !any_cold { return; }
    } else {
        if s.marks[s.ra_layout[0]] != 0 { return; }
        while s.work.len > 0 {
            let b = s.work[s.work.len - 1];
            s.work.pop();
            for k in 0..ssa_succ_count(s, b) {
                let t = ssa_succ(s, b, k);
                if s.marks[t] == 0 { s.marks[t] = 1; s.work.push(t); }
            }
        }
    }
    // Match ssa_find_bare's clean shared SO_RET handling and deduplicate transition targets
    // so wide switch tables jumping to one slow block don't inflate entries past SSA_MAX_ENTRIES.
    var clean_ret: bool[>..] = [];
    clean_ret.resize(s.blocks.len, false);
    for b in s.ra_layout {
        if s.marks[b] == 1 && !own_call[b] && s.blocks[b].term == SO_RET && s.blocks[b].phis < 0 && (s.blocks[b].hi - s.blocks[b].lo) <= 16 {
            clean_ret[b] = true;
        }
    }
    var seen_entry: bool[>..] = [];
    seen_entry.resize(s.blocks.len, false);
    var returns = false;
    var entries: i64 = 0;
    let bare_min = max(0.002, s.blocks[0].freq * 0.05);
    for b in s.ra_layout {
        if s.marks[b] != 0 { continue; }
        if s.blocks[b].term == SO_RET && !ssa_rare(s, b) { returns = true; }
        for k in 0..ssa_succ_count(s, b) {
            let raw_t = ssa_succ(s, b, k);
            if s.marks[raw_t] == 0 { continue; }
            var t = raw_t;
            for _ in 0..16 {
                if s.blocks[t].term != SO_JUMP || s.blocks[t].phis >= 0 || s.blocks[t].lo != s.blocks[t].hi { break; }
                let nxt = s.blocks[t].s0;
                if nxt == t { break; }
                t = nxt;
            }
            if clean_ret[t] {
                var ef = if raw_t != t { s.blocks[raw_t].freq } else { s.blocks[b].freq };
                if raw_t == t && s.blocks[b].term == SO_BRANCH {
                    let other = ssa_succ(s, b, 1 - k);
                    if other >= 0 && other != t { ef = max(0.0, s.blocks[b].freq - s.blocks[other].freq); }
                }
                if !s.blocks[b].cold && ef >= bare_min { returns = true; }
                if !seen_entry[t] { seen_entry[t] = true; entries += 1; }
            } else if !seen_entry[raw_t] {
                seen_entry[raw_t] = true;
                entries += 1;
            }
        }
    }
    if !returns || entries > SSA_MAX_ENTRIES { return; }
    for b in s.ra_layout { if s.marks[b] == 0 { s.work.push(b); } }
    s.ra_part = s.work.len;
    for b in s.ra_layout { if s.marks[b] != 0 { s.work.push(b); } }
    for b, i in s.work { s.ra_layout[i] = b; }
}

fn ssa_part(s: Ssa&) {
    if s.ra_part < 0 { return; }
    let pos = s.blocks[s.ra_layout[s.ra_part]].from;
    for i in 0..s.ra_intervals.len {
        if s.ra_intervals[i].start < pos && s.ra_intervals[i].end > pos { let _ = ssa_split(s, i, pos); }
    }
}

inline fn ssa_rare(s: const Ssa&, b: i64) -> bool { return s.blocks[b].cold || s.blocks[b].freq < 0.002; }

// ---- Machine instructions ----

fn ssa_emit_use(s: Ssa&, v: i64, kind: u8, fixed: i64 = -1, late: bool = false) {
    s.ra_uses.push(SsaUse { value: v as! i32, kind: kind, fixed: fixed as! i32, late: late });
}

fn ssa_begin(s: Ssa&) -> i64 { return s.ra_uses.len; }

fn ssa_finish(s: Ssa&, b: i64, op: u16, v: i64, uses: i64, clobber: u32 = 0, xmm: u16 = 0, fixed: i64 = -1, early: bool = false) {
    var defs = s.ra_defs.len;
    var n: i64 = 0;
    if v >= 0 && op < 0xFF00 && ssa_has_result(op) { s.ra_defs.push(SsaDef { value: v as! i32, fixed: fixed as! i32, early: early }); n = 1; }
    if v >= 0 { s.ra_at[v] = s.ra_code.len; }
    s.ra_code.push(SsaInstr { op: op, value: v as! i32, bb: b as! i32, uses: uses as! i32, uses_len: (s.ra_uses.len - uses) as! i32, defs: defs as! i32, defs_len: n as! i32, clobber: clobber, xmm: xmm });
}

fn ssa_has_result(op: u16) -> bool {
    return !(op == SO_CALL || op == SO_CHECK || op == SO_COPY || op == SO_CLEAR || op >= SO_ENTRY && op <= SO_TRAP || ssa_stores(op) || op == 0x24 || op == 0xFC0A || op == 0xFC0B);
}

// Puts a constant into a register, once for each here (or reuses a hoisted preheader movi).
fn ssa_movi(s: Ssa&, b: i64, c: i64) -> i64 {
    if b >= 0 && b < s.ra_hoist_to.len {
        let dom = s.ra_hoist_to[b];
        if dom >= 0 {
            var k = s.ra_hoist_lo[dom];
            let hi = s.ra_hoist_hi[dom];
            while k < hi {
                if s.ra_hoist_pool[k] == c && s.ra_hoist_pool[k + 1] >= 0 { return s.ra_hoist_pool[k + 1]; }
                k += 2;
            }
        }
    }
    for k in 0..s.ra_movis.len / 2 { if s.ra_movis[k * 2] == c { return s.ra_movis[k * 2 + 1]; } }
    let x = s.values[c];
    let id = s.values.len;
    s.values.push(SsaValue { op: SO_MOVI, ty: x.ty, zero: x.zero, live: true, a: c as! i32, bb: b as! i32, uses: 1, .. });
    s.ra_at.push(-1);
    // The uses of the instruction that needs the constant are not recorded yet.
    ssa_finish(s, b, SO_MOVI, id, s.ra_uses.len);
    s.ra_movis.push(c);
    s.ra_movis.push(id);
    return id;
}

fn ssa_reg(s: Ssa&, b: i64, v: i64) -> i64 { return if v >= 0 && ssa_is_const(s, v) { ssa_movi(s, b, v) } else { v }; }

fn ssa_immediate(s: const Ssa&, v: i64, wide: bool) -> bool {
    if s.values[v].op != SO_CONST || s.values[v].ty != ST_INT { return false; }
    return !wide || ssa_fits(s.values[v].imm as! i64);
}

// Takes back an instruction of this block so that its only user can do its work.
fn ssa_absorb(s: Ssa&, b: i64, v: i64) -> bool {
    let x = s.values[v];
    if x.uses != 1 || x.bb != b || x.folded { return false; }
    let at = s.ra_at[v];
    if at < 0 || s.ra_code[at].op == 0 { return false; }
    if (ssa_loads(x.op) || x.op == 0x23) && x.stamp != s.ra_writes { return false; }
    s.ra_code[at].op = 0;
    s.ra_code[at].uses_len = 0;
    s.ra_code[at].defs_len = 0;
    s.values[v].folded = true;
    return true;
}

fn ssa_is_load(s: const Ssa&, v: i64, wide: bool) -> bool { return s.values[v].op == (if wide { 0x29 } else { 0x28 }); }

fn ssa_use_load(s: Ssa&, v: i64) { if s.values[v].a >= 0 { ssa_emit_use(s, s.values[v].a, USE_REG); } }

// Whether a store writes back what it read with one operation in between, which an instruction does in place. The operation
// then becomes part of the store, with the other operand in b.
fn ssa_updates(s: Ssa&, b: i64, v: i64, index: i64) -> bool {
    let x = s.values[v];
    let y = s.values[x.c];
    let wide = x.op == 0x37;
    let base: u16 = if wide { 0x7C } else { 0x6A };
    if y.op < base || y.op > base + 9 || y.op > base + 1 && y.op < base + 7 || y.uses != 1 || y.bb != b || y.folded { return false; }
    let swap = y.op != base + 1 && ssa_is_load(s, y.b, wide) && s.values[y.b].folded;
    let l = if swap { y.b } else { y.a };
    let m = s.values[l];
    if !ssa_is_load(s, l, wide) || m.a != index || m.b != x.b || m.scale != x.scale || m.bb != b || m.uses != 1 || m.stamp != s.ra_writes { return false; }
    let other = if swap { y.a } else { y.b };
    if s.values[other].folded || !swap && m.folded || ssa_is_const(s, other) && !ssa_immediate(s, other, wide) { return false; }
    if !swap && !ssa_absorb(s, b, l) { return false; }
    if !ssa_absorb(s, b, x.c) { s.failed = true; return false; }
    s.values[x.c].a = l;
    s.values[x.c].b = other;
    return true;
}

// The operands of a test for zero, or -1 if the value has to be in a register or slot.
fn ssa_lower_zero(s: Ssa&, b: i64, x: i64) -> i64 {
    let a = s.values[x];
    if a.op == 0x28 || a.op == 0x29 || a.op == 0x2D {
        if !ssa_absorb(s, b, x) { return -1; }
        let u = ssa_begin(s);
        ssa_use_load(s, x);
        return u;
    }
    if a.op != 0x71 && a.op != 0x83 { return -1; }
    let wide = a.op == 0x83;
    if ssa_is_const(s, a.b) {
        if !ssa_immediate(s, a.b, wide) || !ssa_absorb(s, b, x) { return -1; }
        let load = (ssa_is_load(s, a.a, wide) || s.values[a.a].op == 0x2D && !wide) && ssa_absorb(s, b, a.a);
        let u = ssa_begin(s);
        if load { ssa_use_load(s, a.a); } else { ssa_emit_use(s, a.a, USE_REG); }
        return u;
    }
    // Its second operand may be a load already.
    if s.values[a.b].folded && s.values[a.b].stamp != s.ra_writes || !ssa_absorb(s, b, x) { return -1; }
    let u = ssa_begin(s);
    ssa_emit_use(s, a.a, USE_REG);
    if s.values[a.b].folded { ssa_use_load(s, a.b); } else { ssa_emit_use(s, a.b, USE_REG); }
    return u;
}

// The operands of a comparison that sets the flags.
fn ssa_lower_compare(s: Ssa&, b: i64, v: i64) -> i64 {
    let op = s.values[v].op;
    let x = s.values[v].a;
    let y = s.values[v].b;
    if ssa_tests(op) {
        let p = ssa_reg(s, b, x);
        s.values[v].a = p as! i32;
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_REG);
        return u;
    }
    if op >= 0x5B {
        // The operand that ucomiss reads from memory may be a constant.
        let less = op == 0x5D || op == 0x5F || op == 0x63 || op == 0x65;
        let p = if less && ssa_is_const(s, x) && !ssa_is_const(s, y) { x } else { ssa_reg(s, b, x) };
        let q = if !less && ssa_is_const(s, y) { y } else { ssa_reg(s, b, y) };
        s.values[v].a = p as! i32;
        s.values[v].b = q as! i32;
        let u = ssa_begin(s);
        if !ssa_is_const(s, p) { ssa_emit_use(s, p, USE_REG); }
        if !ssa_is_const(s, q) { ssa_emit_use(s, q, USE_REG); }
        return u;
    }
    let wide = op >= 0x51;
    if ssa_immediate(s, y, wide) {
        if s.values[y].imm == 0 && (op == 0x46 || op == 0x47 || op == 0x51 || op == 0x52) {
            let u = ssa_lower_zero(s, b, x);
            if u >= 0 { return u; }
        }
        let byte = s.values[x].op == 0x2D && s.values[y].imm < 256 && !wide && (op == 0x46 || op & 1 != 0);
        if byte && ssa_absorb(s, b, x) {
            let u = ssa_begin(s);
            ssa_use_load(s, x);
            return u;
        }
        if ssa_is_load(s, x, wide) && ssa_absorb(s, b, x) {
            let u = ssa_begin(s);
            ssa_use_load(s, x);
            return u;
        }
        let u = ssa_begin(s);
        ssa_emit_use(s, x, USE_ANY);
        return u;
    }
    let p = ssa_reg(s, b, x);
    let q = ssa_reg(s, b, y);
    s.values[v].a = p as! i32;
    s.values[v].b = q as! i32;
    if ssa_is_load(s, q, wide) && ssa_absorb(s, b, q) {
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_REG);
        ssa_use_load(s, q);
        return u;
    }
    if ssa_is_load(s, p, wide) && ssa_absorb(s, b, p) {
        let u = ssa_begin(s);
        ssa_use_load(s, p);
        ssa_emit_use(s, q, USE_REG);
        return u;
    }
    let u = ssa_begin(s);
    ssa_emit_use(s, p, USE_REG);
    ssa_emit_use(s, q, USE_ANY);
    return u;
}

// Whether v is a shift that lea does. A shift that others use too stays, but usually all of them are of this kind.
fn ssa_scaled(s: Ssa&, b: i64, v: i64, w32: bool) -> bool {
    let x = s.values[v];
    if x.op != (if w32 { 0x74 } else { 0x86 }) || !ssa_is_const(s, x.b) { return false; }
    let n = s.values[x.b].imm;
    if n < 1 || n > 3 || ssa_is_const(s, x.a) { return false; }
    if ssa_absorb(s, b, v) { return true; }
    if x.uses < 2 || x.bb != b || x.folded { return false; }
    s.values[v].uses -= 1;
    s.values[x.a].uses += 1;
    return true;
}

// Whether a value is 0 or 1 because of how it is computed.
fn ssa_boolean(s: const Ssa&, v: i64) -> bool {
    var x = v;
    for i in 0..8 {
        let y = s.values[x];
        if ssa_compares(y.op) { return !y.rough; }
        if y.op != 0x71 { return false; }
        if ssa_compares(s.values[y.b].op) && !s.values[y.b].rough { return true; }
        x = y.a;
    }
    return false;
}

fn ssa_lower_binary(s: Ssa&, b: i64, v: i64, isa: i32) {
    let x = s.values[v];
    if x.op == 0x71 {
        // One side that is 0 or 1 clears the upper bits of the other.
        let one = if ssa_boolean(s, x.a) { x.b } else if ssa_boolean(s, x.b) { x.a } else { -1 };
        if one >= 0 && one != x.a + x.b - one && s.values[one].uses == 1 && ssa_compares(s.values[one].op) { s.values[one].rough = true; }
    }
    let w32 = x.op <= 0x78;
    let base: u16 = if w32 { 0x6A } else { 0x7C };
    let k = x.op - base;
    if k >= 3 && k <= 6 {
        let q = ssa_reg(s, b, x.b);
        s.values[v].b = q as! i32;
        let u = ssa_begin(s);
        ssa_emit_use(s, x.a, USE_ANY, 0);
        ssa_emit_use(s, q, USE_REG, -1, true);
        ssa_finish(s, b, x.op, v, u, 5, 0, if k <= 4 { 0 } else { 2 });
        return;
    }
    if k >= 10 {
        if ssa_is_const(s, x.b) {
            let p = ssa_reg(s, b, x.a);
            s.values[v].a = p as! i32;
            let u = ssa_begin(s);
            ssa_emit_use(s, p, USE_ANY);
            ssa_finish(s, b, x.op, v, u);
            return;
        }
        let p = ssa_reg(s, b, x.a);
        s.values[v].a = p as! i32;
        let u = ssa_begin(s);
        if isa >= 3 && k <= 12 {
            if ssa_is_load(s, p, !w32) && ssa_absorb(s, b, p) {
                ssa_use_load(s, p);
                ssa_emit_use(s, x.b, USE_REG);
                ssa_finish(s, b, x.op, v, u);
            } else {
                ssa_emit_use(s, p, USE_REG);
                ssa_emit_use(s, x.b, USE_REG);
                ssa_finish(s, b, x.op, v, u);
            }
        } else {
            ssa_emit_use(s, p, USE_ANY, -1, true);
            ssa_emit_use(s, x.b, USE_ANY, 1);
            ssa_finish(s, b, x.op, v, u, 2, 0, -1, true);
        }
        return;
    }
    if ssa_immediate(s, x.b, !w32) {
        let inner = s.values[x.a];
        let sub_ok = k == 1 && inner.op == base && (w32 || ssa_signed(true, s.values[x.b].imm) != -2147483648);
        if (k == 0 && inner.op == x.op || sub_ok) && !ssa_is_const(s, inner.b) && !ssa_is_const(s, inner.a) && !s.values[inner.b].folded && !s.values[inner.a].folded && ssa_absorb(s, b, x.a) {
            s.values[v].op = SO_LEA;
            s.values[v].a = inner.a;
            s.values[v].c = if w32 { 1 } else { 0 };
            s.values[v].imm = if k == 0 { s.values[x.b].imm } else { (0 as u64) - s.values[x.b].imm };
            s.values[v].b = inner.b;
            s.values[v].scale = 0;
            ssa_lower_lea(s, b, v);
            return;
        }
        if k == 0 && inner.op == SO_LEA && inner.c == (if w32 { 1 } else { 0 }) && ssa_fits((inner.imm as! i64) + ssa_signed(w32, s.values[x.b].imm)) && ssa_absorb(s, b, x.a) {
            s.values[v].op = SO_LEA;
            s.values[v].a = inner.a;
            s.values[v].b = inner.b;
            s.values[v].c = inner.c;
            s.values[v].scale = inner.scale;
            s.values[v].imm = ((inner.imm as! i64) + ssa_signed(w32, s.values[x.b].imm)) as! u64;
            ssa_lower_lea(s, b, v);
            return;
        }
        let u = ssa_begin(s);
        ssa_emit_use(s, x.a, USE_ANY);
        ssa_finish(s, b, x.op, v, u);
        return;
    }
    if k <= 1 && ssa_lower_borrow(s, b, v, w32) { return; }
    var p = ssa_reg(s, b, x.a);
    var q = ssa_reg(s, b, x.b);
    if k == 0 {
        for side in 0..2 {
            let i = if side == 0 { q } else { p };
            let o = if side == 0 { p } else { q };
            if ssa_scaled(s, b, i, w32) {
                s.values[v].op = SO_LEA;
                s.values[v].c = if w32 { 1 } else { 0 };
                s.values[v].imm = 0;
                s.values[v].a = o as! i32;
                s.values[v].b = s.values[i].a;
                s.values[v].scale = s.values[s.values[i].b].imm as! u8;
                ssa_lower_lea(s, b, v);
                return;
            }
            let inner = s.values[i];
            let add_imm = inner.op == base;
            let sub_imm = inner.op == base + 1 && ssa_immediate(s, inner.b, !w32) && (w32 || ssa_signed(true, s.values[inner.b].imm) != -2147483648);
            if (add_imm && ssa_immediate(s, inner.b, !w32) || sub_imm) && !ssa_is_const(s, inner.a) && !s.values[inner.a].folded && !s.values[o].folded && ssa_absorb(s, b, i) {
                s.values[v].op = SO_LEA;
                s.values[v].c = if w32 { 1 } else { 0 };
                s.values[v].imm = if add_imm { s.values[inner.b].imm } else { (0 as u64) - s.values[inner.b].imm };
                s.values[v].a = o as! i32;
                s.values[v].b = inner.a;
                s.values[v].scale = 0;
                ssa_lower_lea(s, b, v);
                return;
            }
        }
    }
    if ssa_is_load(s, p, !w32) && !ssa_is_load(s, q, !w32) && k != 1 { let t = p; p = q; q = t; }
    s.values[v].a = p as! i32;
    s.values[v].b = q as! i32;
    if ssa_is_load(s, q, !w32) && ssa_absorb(s, b, q) {
        // The result may not replace the index before it is used.
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_ANY);
        if s.values[q].a >= 0 { ssa_emit_use(s, s.values[q].a, USE_REG, -1, true); }
        ssa_finish(s, b, x.op, v, u, 0, 0, -1, true);
        return;
    }
    let u = ssa_begin(s);
    ssa_emit_use(s, p, USE_ANY);
    ssa_emit_use(s, q, USE_ANY);
    ssa_finish(s, b, x.op, v, u);
}

// Borrows between the parts of long numbers: the highest bit of one part goes to the carry flag and from there to the next.
fn ssa_lower_borrow(s: Ssa&, b: i64, v: i64, w32: bool) -> bool {
    let x = s.values[v];
    let adds = x.op == 0x6A || x.op == 0x7C;
    for side in 0..(if adds { 2 } else { 1 }) {
        let q = if side == 0 { x.b } else { x.a };
        let p = if side == 0 { x.a } else { x.b };
        let y = s.values[q];
        if y.op != (if w32 { 0x76 } else { 0x88 }) || !ssa_is_const(s, y.b) || s.values[y.b].imm != (if w32 { 31 } else { 63 })
            || ssa_is_const(s, y.a) || ssa_is_const(s, p) || !ssa_absorb(s, b, q) {
            // Fold `t + (t == 0)` where `t = x + 1` (non-zero wrapping counter) into `add d, 1; adc d, 0`.
            if adds && w32 && y.op == 0x46 && y.uses == 1 && y.bb == b && !y.folded
                && ((y.a == p && ssa_is_const(s, y.b) && s.values[y.b].imm == 0)
                    || (y.b == p && ssa_is_const(s, y.a) && s.values[y.a].imm == 0))
                && s.ra_at[q] >= 0 && s.ra_code[s.ra_at[q]].op != 0 {
                let pv = s.values[p];
                if pv.op == 0x6A && pv.uses == 2 && pv.bb == b && !pv.folded
                    && s.ra_at[p] >= 0 && s.ra_code[s.ra_at[p]].op == 0x6A {
                    var orig: i64 = -1;
                    if ssa_is_const(s, pv.b) && (s.values[pv.b].imm & 0xFFFFFFFF) == 1 && !ssa_is_const(s, pv.a) && !s.values[pv.a].folded {
                        orig = pv.a;
                    } else if ssa_is_const(s, pv.a) && (s.values[pv.a].imm & 0xFFFFFFFF) == 1 && !ssa_is_const(s, pv.b) && !s.values[pv.b].folded {
                        orig = pv.b;
                    }
                    if orig >= 0 && ssa_absorb(s, b, q) {
                        s.values[p].uses = 1;
                        if ssa_absorb(s, b, p) {
                            s.values[v].op = SO_BORROW;
                            s.values[v].scale = 2;
                            s.values[v].imm = 31;
                            s.values[v].a = orig as! i32;
                            s.values[v].b = -1;
                            let u = ssa_begin(s);
                            ssa_emit_use(s, orig, USE_ANY);
                            ssa_finish(s, b, SO_BORROW, v, u);
                            return true;
                        }
                    }
                }
            }
            continue;
        }
        s.values[v].op = SO_BORROW;
        s.values[v].scale = if adds { 1 } else { 0 };
        s.values[v].imm = if w32 { 31 } else { 63 };
        s.values[v].a = p;
        s.values[v].b = y.a;
        let u = ssa_begin(s);
        ssa_emit_use(s, p, USE_ANY);
        ssa_emit_use(s, y.a, USE_ANY);
        ssa_finish(s, b, SO_BORROW, v, u);
        return true;
    }
    return false;
}

fn ssa_lower_lea(s: Ssa&, b: i64, v: i64) {
    let u = ssa_begin(s);
    ssa_emit_use(s, s.values[v].a, USE_REG);
    ssa_emit_use(s, s.values[v].b, USE_REG);
    ssa_finish(s, b, SO_LEA, v, u);
}

// Where result k of a function with a register entry is, if those that do not fit into registers start at `rest`. Vectors
// are in XMM0 and up in their order.
fn ssa_result_place(m: const wdec::Module&, ty: wtype::SubTypeRec, k: i64, rest: i64) -> i64 {
    if ssa_kind(m.val_types[ty.start2 + k]) == ST_V128 {
        var before: i64 = 0;
        for i in 0..k { if ssa_kind(m.val_types[ty.start2 + i]) == ST_V128 { before += 1; } }
        return LOC_XMM + before;
    }
    return if k < SSA_RESULTS.len { SSA_RESULTS[k] as i64 } else { rest + (k - SSA_RESULTS.len) * 8 };
}

// The count of these results.
fn ssa_rest(results: i64) -> i64 { return max(results - SSA_RESULTS.len, 0); }

// The stack slots that values of these types take between functions.

fn ssa_width(m: const wdec::Module&, start: i64, len: i64) -> i64 {
    var n: i64 = 0;
    for k in 0..len { n += if ssa_kind(m.val_types[start + k]) == ST_V128 { 2 } else { 1 }; }
    return n;
}

// Adds the place of each parameter of a function with a register entry: a register, or -1 - k for word k of those on the
// stack, which are pushed in order. Gives the count of these.
fn ssa_places(m: const wdec::Module&, ty: wtype::SubTypeRec, places: i64[>..]&, arg_regs: i64 = 5) -> i64 {
    let limit: i64 = arg_regs;
    var scalars: i64 = 0;
    var vectors: i64 = 0;
    for i in 0..ty.len1 {
        if m.val_types[ty.start1 + i].kind == wtype::ValKind.V128 { places.push(LOC_XMM + vectors); vectors += 1; continue; }
        places.push(if scalars < limit { SSA_WIDE_ARGS[scalars] as i64 } else { limit - 1 - scalars });
        scalars += 1;
    }
    return max(scalars - limit, 0);
}

fn ssa_lower_call(s: Ssa&, m: const wdec::Module&, b: i64, v: i64, i: i64) {
    let x = s.values[v];
    let table = x.scale == 1;
    let f = x.imm as i64;
    let ty = ssa_callee_type(m, x);
    let fast = table || s.labels[f] >= 0;
    let u = ssa_begin(s);
    let width = ssa_width(m, ty.start1, ty.len1);
    let own = s.places.len;
    let arg_regs: i64 = if !table && f < s.wide_args.len && s.wide_args[f] { if s.six_abi { 6 } else { 7 } } else { 5 };
    let words = if fast { ssa_places(m, ty, s.places, arg_regs) } else { width };
    let bytes = (words + (if fast { ssa_rest(ty.len2) } else { 0 })) * 8;
    var at = width;
    s.ra_out_bytes = max(s.ra_out_bytes, bytes);
    var param_gpr: u32 = 0;
    var param_xmm: u16 = 0;
    if table { ssa_emit_use(s, s.args[x.a + x.b - 1], USE_ANY, SSA_CALLEE as i64); }
    for k in 0..ty.len1 {
        let o = s.args[x.a + k];
        at -= if s.values[o].ty == ST_V128 { 2 } else { 1 };
        if fast {
            let to = s.places[own + k];
            if to >= 0 && to < 16 { param_gpr |= (1 as u32) << (to as! u32); }
            else if to >= LOC_XMM && to < LOC_XMM + SSA_XMM_COUNT { param_xmm |= (1 as u16) << ((to - LOC_XMM) as! u32); }
            ssa_emit_use(s, o, USE_ANY, if to >= 0 { to } else { LOC_OUT + (words + to) * 8 });
        } else { ssa_emit_use(s, o, USE_ANY, LOC_OUT + at * 8); }
    }
    s.places.resize(own, 0);
    var res_gpr: u32 = 0;
    var res_xmm: u16 = 0;
    if fast {
        for k in 0..ty.len2 {
            let to = ssa_result_place(m, ty, k, LOC_OUT);
            if to < 16 { res_gpr |= (1 as u32) << (to as! u32); }
            else if to < LOC_OUT { res_xmm |= (1 as u16) << ((to - LOC_XMM) as! u32); }
        }
    }
    let defs = s.ra_defs.len;
    for j in i + 1..s.blocks[b].hi {
        let r = s.list[j];
        if s.values[r].op != SO_RESULT || s.values[r].a != v { break; }
        if !s.values[r].live { continue; }
        let k = s.values[r].b;
        s.ra_at[r] = s.ra_code.len;
        let to = if fast { ssa_result_place(m, ty, k as i64, LOC_OUT + words * 8) } else { LOC_OUT + (width - ssa_width(m, ty.start2, k + 1)) * 8 };
        s.ra_defs.push(SsaDef { value: r as! i32, fixed: to as! i32, .. });
    }
    // A call can stop the program, which later loads may not do first.
    if table || s.writes[f] || s.guarded { s.ra_writes += 1; }
    let call_clob: u32 = if !fast { (s.vol | s.pres) & ~SSA_KEPT }
        else if !table && f < s.call_clobbers.len { (s.call_clobbers[f] | param_gpr | res_gpr) & s.vol }
        else { s.vol };
    let call_xm: u16 = if !fast || table { SSA_XMM_ALL }
        else if f < s.call_xmm.len { (s.call_xmm[f] | param_xmm | res_xmm) & SSA_XMM_ALL }
        else { SSA_XMM_ALL };
    s.ra_code.push(SsaInstr { op: SO_CALL, value: v as! i32, bb: b as! i32, uses: u as! i32, uses_len: (s.ra_uses.len - u) as! i32, defs: defs as! i32, defs_len: (s.ra_defs.len - defs) as! i32,
        clobber: call_clob, xmm: call_xm });
}

// Whether the branch at the end of b can compute a value itself.
fn ssa_near(s: const Ssa&, b: i64, v: i64) -> bool {
    let x = s.values[v];
    return x.uses == 1 && !x.folded && (x.bb == b || s.blocks[x.bb].header == s.blocks[b].header && (s.blocks[x.bb].freq * 1.01 >= s.blocks[b].freq || s.blocks[b].only == x.bb));
}

// Whether an early exit from block b to `exit` is unlikely compared to falling through to `fall`.
inline fn ssa_unlikely(s: const Ssa&, b: i64, exit: i64, fall: i64) -> bool {
    if ssa_rare(s, exit) || s.blocks[exit].freq < s.blocks[b].freq * 0.20 { return true; }
    return s.blocks[fall].preds == 1 && s.blocks[fall].freq > s.blocks[b].freq * 0.80;
}

// Whether all parts of a condition joined by op can be tested one after the other. With mark, they become part of the branch.
recursive fn ssa_joins(s: Ssa&, b: i64, v: i64, op: u16, mark: bool) -> bool {
    let x = s.values[v];
    if x.op == SO_CONST { return false; }
    if x.op == op && ssa_near(s, b, v) {
        if mark { s.values[v].folded = true; s.values[v].scale = 1; }
        return ssa_joins(s, b, x.a, op, mark) && ssa_joins(s, b, x.b, op, mark);
    }
    if ssa_compares(x.op) { if mark && ssa_near(s, b, v) { s.values[v].folded = true; } return true; }
    return op == 0x72;
}

recursive fn ssa_lower_joined(s: Ssa&, b: i64, v: i64) {
    let x = s.values[v];
    if !x.folded { ssa_emit_use(s, v, USE_ANY); return; }
    if ssa_compares(x.op) { let _ = ssa_lower_compare(s, b, v); return; }
    ssa_lower_joined(s, b, x.a);
    // A jump may come before the second part, so loads there have to happen earlier.
    if s.guarded { s.ra_writes += 1; }
    ssa_lower_joined(s, b, x.b);
}

fn ssa_lower(s: Ssa&, m: const wdec::Module&, params: i64, isa: i32) {
    s.ra_code.clear();
    s.ra_uses.clear();
    s.ra_defs.clear();
    s.ra_at.clear();
    s.ra_at.resize(s.values.len, -1);
    s.ra_out_bytes = 0;
    s.ra_writes = 0;
    // Plan loop-invariant 64-bit constant (SO_MOVI) hoisting for call-free loops.
    let nb = s.blocks.len;
    s.ra_hoist_to.clear();
    s.ra_hoist_to.resize(nb, -1);
    s.ra_hoist_lo.clear();
    s.ra_hoist_lo.resize(nb, 0);
    s.ra_hoist_hi.clear();
    s.ra_hoist_hi.resize(nb, 0);
    s.ra_hoist_pool.clear();
    var lpos: i64[>..] = [];
    lpos.resize(nb, -1);
    for b, idx in s.ra_layout { lpos[b] = idx; }
    var loop_calls: bool[>..] = [];
    loop_calls.resize(nb, false);
    var func_has_call = false;
    for b in s.ra_layout {
        var h = s.blocks[b].header;
        var has_call = false;
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let x = s.values[s.list[i]];
            if !x.live { continue; }
            if x.op == SO_CALL && x.scale == 0 && (x.imm as i64) == s.cas_func { continue; }
            if x.op == SO_CALL || x.op == 0x40 || x.op == 0xFC0A || x.op == 0xFC0B { has_call = true; func_has_call = true; break; }
        }
        if has_call {
            while h >= 0 { loop_calls[h] = true; h = s.blocks[h].outer; }
        }
    }
    var any_hoist = false;
    var dom_is_pre: bool[>..] = [];
    dom_is_pre.resize(nb, false);
    for b in s.ra_layout {
        var h = s.blocks[b].header;
        var top: i64 = -1;
        while h >= 0 && !loop_calls[h] { top = h; h = s.blocks[h].outer; }
        if top < 0 { continue; }
        // Prefer a dedicated outside preheader block (after loop-entry guard branches) over idom.
        var pre: i64 = -1;
        var outside_preds: i64 = 0;
        for k in 0..s.blocks[top].preds {
            let p = s.pred_pool[s.blocks[top].pred + k];
            if !ssa_inside(s, p, top) {
                outside_preds += 1;
                pre = p;
            }
        }
        let is_pre = outside_preds == 1 && pre >= 0 && s.blocks[pre].term == SO_JUMP && lpos[pre] >= 0 && lpos[pre] < lpos[b];
        let dom = if is_pre { pre } else { s.blocks[top].idom };
        if dom < 0 || lpos[dom] < 0 || lpos[dom] >= lpos[b] || s.blocks[dom].cold { continue; }
        if !is_pre && dom == 0 && s.blocks[dom].term == SO_BRANCH && s.blocks[top].freq <= s.blocks[dom].freq * 1.5 { continue; }
        if s.ra_part > 0 && lpos[dom] < s.ra_part && lpos[b] >= s.ra_part { continue; }
        if s.blocks[b].freq <= 0.0 { continue; }
        s.ra_hoist_to[b] = dom;
        if is_pre { dom_is_pre[dom] = true; }
        any_hoist = true;
    }
    if any_hoist {
        let hoist_cap: i64 = if !func_has_call { 3 } else { 4 };
        var hdoms: i64[>..] = [];
        var hconsts: i64[>..] = [];
        var hfreqs: f64[>..] = [];
        var hlast_b: i64[>..] = [];
        var ops: i64[3] = [0; 3];
        for b in s.ra_layout {
            let dom = s.ra_hoist_to[b];
            if dom < 0 { continue; }
            for i in s.blocks[b].lo..s.blocks[b].hi {
                let v = s.list[i];
                let x = s.values[v];
                if !x.live || x.op == SO_RESULT || x.op == SO_PARAM { continue; }
                let n = ssa_operands(s, v, ops);
                for k in 0..n {
                    let opv = ops[k];
                    if opv >= 0 && ssa_is_const(s, opv) {
                        let cx = s.values[opv];
                        if cx.ty == ST_INT && !ssa_fits(cx.imm as! i64) {
                            var found: i64 = -1;
                            for j in 0..hdoms.len {
                                if hdoms[j] == dom && hconsts[j] == opv { found = j; break; }
                            }
                            if found >= 0 {
                                if hlast_b[found] != b {
                                    hfreqs[found] += s.blocks[b].freq;
                                    hlast_b[found] = b;
                                }
                            } else {
                                hdoms.push(dom);
                                hconsts.push(opv);
                                hfreqs.push(s.blocks[b].freq);
                                hlast_b.push(b);
                            }
                        }
                    }
                }
            }
        }
        for b in s.ra_layout {
            let lo = s.ra_hoist_pool.len;
            var cnt: i64 = 0;
            let need_f = s.blocks[b].freq * (if dom_is_pre[b] { 1.35 } else { 2.0 });
            for j in 0..hdoms.len {
                if hdoms[j] == b && hfreqs[j] > need_f && cnt < hoist_cap {
                    s.ra_hoist_pool.push(hconsts[j]);
                    s.ra_hoist_pool.push(-1);
                    cnt += 1;
                }
            }
            s.ra_hoist_lo[b] = lo;
            s.ra_hoist_hi[b] = s.ra_hoist_pool.len;
        }
    }
    // Comparisons that only decide a branch or a selection are part of it.
    for b in s.ra_layout {
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let v = s.values[s.list[i]];
            if v.op != SO_SELECT || !v.live { continue; }
            let c = s.values[v.c];
            if c.uses == 1 && c.bb == b && ssa_compares(c.op) { s.values[v.c].folded = true; }
        }
    }
    for b in s.ra_layout {
        if s.blocks[b].term != SO_BRANCH { continue; }
        let c = s.blocks[b].cond;
        let x = s.values[c];
        if ssa_compares(x.op) { if ssa_near(s, b, c) { s.values[c].folded = true; } continue; }
        // If one outcome is unlikely, comparisons joined by `or` or `and` are jumps of their own.
        if x.op == 0x72 && ssa_unlikely(s, b, s.blocks[b].s0, s.blocks[b].s1) || x.op == 0x71 && ssa_unlikely(s, b, s.blocks[b].s1, s.blocks[b].s0) {
            let one = ssa_near(s, b, x.a) && ssa_compares(s.values[x.a].op) || ssa_near(s, b, x.b) && ssa_compares(s.values[x.b].op);
            if one && ssa_near(s, b, c) && ssa_joins(s, b, c, x.op, false) { let _ = ssa_joins(s, b, c, x.op, true); }
        }
    }
    for b in s.ra_layout {
        s.blocks[b].from = s.ra_code.len * 4;
        s.ra_movis.clear();
        s.ra_writes += 1;
        if b == 0 {
            let defs = s.ra_defs.len;
            for p in 0..params {
                let v = s.list[p];
                if !s.values[v].live { continue; }
                s.ra_at[v] = 0;
                s.ra_defs.push(SsaDef { value: v as! i32, fixed: max(s.places[p], LOC_NONE) as! i32, .. });
            }
            s.ra_code.push(SsaInstr { op: SO_ENTRY, defs: defs as! i32, defs_len: (s.ra_defs.len - defs) as! i32, .. });
        }
        for i in s.blocks[b].lo..s.blocks[b].hi {
            let v = s.list[i];
            let x = s.values[v];
            let op = x.op;
            if !x.live || x.folded || op == SO_RESULT || op == SO_PARAM { continue; }
            if op == SO_CALL { ssa_lower_call(s, m, b, v, i); continue; }
            if op == 0x3F || op == SO_RECORD { ssa_finish(s, b, op, v, s.ra_uses.len); continue; }
            if ssa_loads(op) || op == 0x23 {
                s.values[v].stamp = s.ra_writes as! i32;
                let p = if op == 0x23 { -1 } else { ssa_reg(s, b, x.a) };
                if op != 0x23 { s.values[v].a = p as! i32; }
                let u = ssa_begin(s);
                if p >= 0 { ssa_emit_use(s, p, USE_REG); }
                ssa_finish(s, b, op, v, u);
                continue;
            }
            if ssa_lane_loads(op) {
                let p = ssa_reg(s, b, x.a);
                let q = ssa_reg(s, b, x.c);
                s.values[v].a = p as! i32;
                s.values[v].c = q as! i32;
                let u = ssa_begin(s);
                ssa_emit_use(s, q, USE_REG);
                if p >= 0 { ssa_emit_use(s, p, USE_REG); }
                ssa_finish(s, b, op, v, u);
                s.ra_writes += 1;
                continue;
            }
            if op == 0x40 {
                let u = ssa_begin(s);
                ssa_emit_use(s, x.a, USE_ANY, 1);
                ssa_finish(s, b, op, v, u, SSA_VOLATILE, 0, 0);
                s.ra_writes += 1;
                continue;
            }
            if ssa_stores(op) || op == 0x24 {
                let p = if op == 0x24 { -1 } else { ssa_reg(s, b, x.a) };
                var q = if op == 0x24 { x.a } else { x.c };
                if (op == 0x36 || op == 0x37) && ssa_updates(s, b, v, p) {
                    s.values[v].a = p as! i32;
                    let y = s.values[q];
                    let u = ssa_begin(s);
                    if p >= 0 { ssa_emit_use(s, p, USE_REG); }
                    if !ssa_is_const(s, y.b) { ssa_emit_use(s, y.b, USE_REG); }
                    ssa_finish(s, b, op, v, u);
                    s.ra_writes += 1;
                    continue;
                }
                if !ssa_immediate(s, q, op == 0x37 || op == 0x24) { q = ssa_reg(s, b, q) as! i32; }
                if op == 0x24 { s.values[v].a = q; } else { s.values[v].a = p as! i32; s.values[v].c = q; }
                let u = ssa_begin(s);
                if p >= 0 { ssa_emit_use(s, p, USE_REG); }
                if !ssa_is_const(s, q) { ssa_emit_use(s, q, USE_REG); }
                ssa_finish(s, b, op, v, u);
                s.ra_writes += 1;
                continue;
            }
            if op == SO_CAS {
                let idx = if x.a >= 0 { ssa_reg(s, b, x.a) } else { -1 };
                let q = ssa_reg(s, b, x.c);
                s.values[v].a = idx as! i32;
                s.values[v].c = q as! i32;
                let u = ssa_begin(s);
                ssa_emit_use(s, x.b, USE_ANY, 0);
                if idx >= 0 { ssa_emit_use(s, idx, USE_REG, -1, true); }
                ssa_emit_use(s, q, USE_REG, -1, true);
                ssa_finish(s, b, SO_CAS, v, u, 1, 0, 0);
                s.ra_writes += 1;
                continue;
            }
            if op == SO_CHECK {
                let p = ssa_reg(s, b, x.a);
                s.values[v].a = p as! i32;
                let u = ssa_begin(s);
                ssa_emit_use(s, p, if s.six_abi || s.wide_abi { USE_REG } else { USE_ANY });
                ssa_finish(s, b, op, v, u);
                continue;
            }
            if op == SO_COPY || op == SO_CLEAR {
                let u = ssa_begin(s);
                if x.a >= 0 { ssa_emit_use(s, x.a, USE_REG); }
                if x.b >= 0 { ssa_emit_use(s, x.b, USE_REG); }
                var xm: u16 = 0;
                if op == SO_COPY && x.c > 128 {
                    let extra = ((x.c as i64) + 31) / 32 - 4;
                    xm = (((1 as u32) << (extra as! u32)) - 1) as! u16;
                }
                ssa_finish(s, b, op, v, u, 0, xm);
                s.ra_writes += 1;
                continue;
            }
            if op == 0xFC0A || op == 0xFC0B {
                let u = ssa_begin(s);
                ssa_emit_use(s, x.a, USE_ANY, 7);
                ssa_emit_use(s, x.b, USE_ANY, if op == 0xFC0A { 11 } else { 0 });
                ssa_emit_use(s, x.c, USE_ANY, 1);
                ssa_finish(s, b, op, v, u, SSA_VOLATILE, 0x000F);
                s.ra_writes += 1;
                continue;
            }
            if ssa_compares(op) {
                let u = ssa_lower_compare(s, b, v);
                ssa_finish(s, b, op, v, u);
                continue;
            }
            if op >= 0x6A && op <= 0x78 || op >= 0x7C && op <= 0x8A {
                ssa_lower_binary(s, b, v, isa);
                if s.guarded && ssa_can_trap(op) { s.ra_writes += 1; }
                continue;
            }
            if op == SO_SWAP {
                let load = isa >= 3 && ssa_is_load(s, x.a, !x.zero) && ssa_absorb(s, b, x.a);
                let u = ssa_begin(s);
                if load { ssa_use_load(s, x.a); } else { ssa_emit_use(s, x.a, USE_ANY); }
                ssa_finish(s, b, op, v, u);
                continue;
            }
            if op == SO_SELECT { ssa_lower_select(s, b, v, isa); continue; }
            if op >= 0xFD00 { ssa_lower_simd(s, b, v, isa); continue; }
            if ssa_lower_float(s, b, v) { continue; }
            if (op == 0xA7 || op == 0xAC) && ssa_is_load(s, x.a, op == 0xA7) && ssa_absorb(s, b, x.a) {
                let u = ssa_begin(s);
                ssa_use_load(s, x.a);
                ssa_finish(s, b, op, v, u);
                continue;
            }
            let p = ssa_reg(s, b, x.a);
            let q = if x.b >= 0 { ssa_reg(s, b, x.b) } else { -1 };
            s.values[v].a = p as! i32;
            s.values[v].b = q as! i32;
            let u = ssa_begin(s);
            ssa_emit_use(s, p, if op == 0xA7 || op == 0xAC { USE_ANY } else { USE_REG });
            if q >= 0 { ssa_emit_use(s, q, USE_REG); }
            ssa_finish(s, b, op, v, u);
        }
        if s.ra_hoist_lo[b] < s.ra_hoist_hi[b] {
            var hk = s.ra_hoist_lo[b];
            let hhi = s.ra_hoist_hi[b];
            while hk < hhi {
                let hc = s.ra_hoist_pool[hk];
                s.ra_hoist_pool[hk + 1] = ssa_movi(s, b, hc);
                hk += 2;
            }
        }
        let term = s.blocks[b].term;
        let c = s.blocks[b].cond;
        if term == SO_BRANCH {
            var u: i64 = -1;
            if s.values[c].op == SO_CONST { u = ssa_begin(s); }
            else if s.values[c].folded { u = ssa_begin(s); ssa_lower_joined(s, b, c); }
            else {
                u = ssa_lower_zero(s, b, c);
                if u < 0 { u = ssa_begin(s); ssa_emit_use(s, c, USE_ANY); }
            }
            ssa_finish(s, b, term, -1, u);
        } else if term == SO_TABLE {
            let u = ssa_begin(s);
            ssa_emit_use(s, c, USE_ANY, 0);
            ssa_finish(s, b, term, -1, u, 7);
        } else if term == SO_RET && s.blocks[b].tail >= 0 {
            let x = s.values[s.blocks[b].tail];
            let f = x.imm as i64;
            let own = s.places.len;
            let arg_regs: i64 = if f < s.wide_args.len && s.wide_args[f] { if s.six_abi { 6 } else { 7 } } else { 5 };
            let _ = ssa_places(m, m.subtypes[wdec_func_type(m, f as! u32)], s.places, arg_regs);
            let u = ssa_begin(s);
            for k in 0..x.b { ssa_emit_use(s, s.args[x.a + k], USE_ANY, s.places[own + k]); }
            s.places.resize(own, 0);
            ssa_finish(s, b, term, -1, u);
            s.ra_code[s.ra_code.len - 1].tail = f as! i32;
        } else if term == SO_RET {
            let u = ssa_begin(s);
            let own = m.subtypes[m.functions[s.body]];
            for k in 0..s.results { ssa_emit_use(s, s.args[c + k], USE_ANY, ssa_result_place(m, own, k, LOC_BACK)); }
            ssa_finish(s, b, term, -1, u);
        } else { ssa_finish(s, b, term, -1, s.ra_uses.len); }
        s.blocks[b].to = s.ra_code.len * 4;
    }
}

// ---- Lifetimes ----

inline fn ssa_bit(set: const u64[:], at: i64) -> bool { return set[at >> 6] >> ((at & 63) as u32) & 1 != 0; }

fn ssa_note_global(s: Ssa&, v: i64) {
    if s.ra_global[v] < 0 { s.ra_global[v] = s.ra_globals.len; s.ra_globals.push(v); }
}

fn ssa_def_block(s: const Ssa&, v: i64) -> i64 { return s.values[v].bb; }

fn ssa_liveness(s: Ssa&) {
    s.ra_global.clear();
    s.ra_global.resize(s.values.len, -1);
    s.ra_globals.clear();
    for c in s.ra_code {
        for u in c.uses..c.uses + c.uses_len {
            let v = s.ra_uses[u].value;
            if s.values[v].op != SO_CONST && s.values[v].bb != c.bb { ssa_note_global(s, v); }
        }
    }
    for b in s.ra_layout {
        var phi = s.blocks[b].phis;
        while phi >= 0 {
            let x = s.values[phi];
            if x.live && x.same < 0 {
                for k in 0..x.b {
                    let a = s.args[x.a + k];
                    if a < 0 || s.values[a].op == SO_CONST { continue; }
                    if s.values[a].bb != s.pred_pool[s.blocks[b].pred + k] { ssa_note_global(s, a); }
                }
            }
            phi = x.next;
        }
    }
    let words = (s.ra_globals.len + 63) >> 6;
    s.ra_words = words;
    let size = words * s.blocks.len;
    s.ra_live_in.clear(); s.ra_live_in.resize(size, 0);
    s.ra_live_out.clear(); s.ra_live_out.resize(size, 0);
    if words == 0 { return; }
    // live_in starts as what a block reads.
    for c in s.ra_code {
        for u in c.uses..c.uses + c.uses_len {
            let v = s.ra_uses[u].value;
            let g = s.ra_global[v];
            if g >= 0 && s.values[v].bb != c.bb { s.ra_live_in[c.bb * words + (g >> 6)] |= (1 as u64) << ((g & 63) as u32); }
        }
    }
    s.ra_kill.clear(); s.ra_kill.resize(size, 0);
    for v, g in s.ra_globals { s.ra_kill[s.values[v].bb * words + (g >> 6)] |= (1 as u64) << ((g & 63) as u32); }
    for b in s.ra_layout {
        var phi = s.blocks[b].phis;
        while phi >= 0 {
            let x = s.values[phi];
            if x.live && x.same < 0 {
                for k in 0..x.b {
                    let a = s.args[x.a + k];
                    if a < 0 || s.ra_global[a] < 0 { continue; }
                    let p = s.pred_pool[s.blocks[b].pred + k];
                    if s.values[a].bb != p { let g = s.ra_global[a]; s.ra_live_in[p * words + (g >> 6)] |= (1 as u64) << ((g & 63) as u32); }
                }
            }
            phi = x.next;
        }
    }
    var changed = true;
    while changed {
        changed = false;
        var i = s.order.len - 1;
        while i >= 0 {
            let b = s.order[i];
            i -= 1;
            if !s.blocks[b].reached { continue; }
            for k in 0..ssa_succ_count(s, b) {
                let t = ssa_succ(s, b, k);
                for w in 0..words {
                    let add = s.ra_live_in[t * words + w] & ~s.ra_live_out[b * words + w];
                    if add == 0 { continue; }
                    s.ra_live_out[b * words + w] |= add;
                    let grown = add & ~s.ra_kill[b * words + w] & ~s.ra_live_in[b * words + w];
                    if grown != 0 { s.ra_live_in[b * words + w] |= grown; changed = true; }
                }
            }
        }
    }
}

fn ssa_span(s: Ssa&, v: i64, lo: i64, hi: i64) {
    var i = s.ra_first[v];
    if i < 0 {
        i = s.ra_intervals.len;
        s.ra_intervals.push(SsaInterval { value: v as! i32, end: hi as! i32, .. });
        s.ra_first[v] = i;
    }
    let head = s.ra_intervals[i].span;
    if head >= 0 && s.ra_spans[head].lo <= hi {
        s.ra_spans[head].lo = min(s.ra_spans[head].lo, lo as! i32);
        s.ra_spans[head].hi = max(s.ra_spans[head].hi, hi as! i32);
        s.ra_intervals[i].end = max(s.ra_intervals[i].end, hi as! i32); // a later use in the same instruction
    } else {
        s.ra_spans.push(SsaSpan { lo: lo as! i32, hi: hi as! i32, next: head });
        s.ra_intervals[i].span = (s.ra_spans.len - 1) as! i32;
    }
    s.ra_intervals[i].start = s.ra_spans[s.ra_intervals[i].span].lo;
}

fn ssa_point(s: Ssa&, v: i64, pos: i64, kind: u8) {
    let i = s.ra_first[v];
    // An instruction such as x / x uses a value early and late.
    var before: i64 = -1;
    var next = s.ra_intervals[i].point;
    while next >= 0 && s.ra_points[next].pos < pos { before = next; next = s.ra_points[next].next; }
    s.ra_points.push(SsaPoint { pos: pos as! i32, kind: kind, next: next });
    let point = (s.ra_points.len - 1) as! i32;
    if before >= 0 { s.ra_points[before].next = point; } else { s.ra_intervals[i].point = point; }
}

fn ssa_start(s: Ssa&, v: i64, pos: i64) {
    if s.ra_first[v] < 0 { ssa_span(s, v, pos, pos + 1); }
    let i = s.ra_first[v];
    s.ra_spans[s.ra_intervals[i].span].lo = pos as! i32;
    s.ra_intervals[i].start = pos as! i32;
}

// Whether a value is live at the end of a block.
inline fn ssa_leaves(s: const Ssa&, b: i64, v: i64) -> bool {
    let g = s.ra_global[v];
    return g >= 0 && s.ra_live_out[b * s.ra_words + (g >> 6)] >> ((g & 63) as u32) & 1 != 0;
}

fn ssa_intervals(s: Ssa&) {
    s.ra_first.clear();
    s.ra_first.resize(s.values.len, -1);
    s.ra_intervals.clear();
    s.ra_spans.clear();
    s.ra_points.clear();
    // A value that is live from one block into the next keeps its open span: it gets its start only where that ends.
    let words = s.ra_words;
    var bi = s.ra_layout.len - 1;
    while bi >= 0 {
        let b = s.ra_layout[bi];
        let after = if bi + 1 < s.ra_layout.len { s.ra_layout[bi + 1] * words } else { -1 };
        bi -= 1;
        let from = s.blocks[b].from;
        let to = s.blocks[b].to;
        for w in 0..words {
            let out = s.ra_live_out[b * words + w];
            let open = if after >= 0 { s.ra_live_in[after + w] } else { 0 };
            var bits = open & ~out;
            while bits != 0 {
                let g = w * 64 + ssa_lowest(bits);
                bits = bits & (bits - 1);
                ssa_start(s, s.ra_globals[g], to);
            }
            bits = out & ~open;
            while bits != 0 {
                let g = w * 64 + ssa_lowest(bits);
                bits = bits & (bits - 1);
                ssa_span(s, s.ra_globals[g], from, to);
            }
        }
        for k in 0..ssa_succ_count(s, b) {
            let t = ssa_succ(s, b, k);
            var phi = s.blocks[t].phis;
            if phi < 0 { continue; }
            let e = ssa_pred_index(s, t, b);
            while phi >= 0 {
                let x = s.values[phi];
                if x.live && x.same < 0 {
                    let a = s.args[x.a + e];
                    if a >= 0 && s.values[a].op != SO_CONST && !ssa_leaves(s, b, a) { ssa_span(s, a, from, to); }
                }
                phi = x.next;
            }
        }
        var i = to / 4 - 1;
        while i >= from / 4 {
            let c = s.ra_code[i];
            let p = i * 4;
            for d in c.defs..c.defs + c.defs_len {
                let x = s.ra_defs[d];
                ssa_start(s, x.value, if x.early { p + 1 } else { p + 2 });
                ssa_point(s, x.value, if x.early { p + 1 } else { p + 2 }, if x.fixed == -1 && c.op != SO_ENTRY { USE_REG } else { USE_ANY });
            }
            for u in c.uses..c.uses + c.uses_len {
                let x = s.ra_uses[u];
                if s.values[x.value].op == SO_CONST { continue; }
                if !ssa_leaves(s, b, x.value) { ssa_span(s, x.value, from, if x.late { p + 2 } else { p + 1 }); }
                // Only moves can take a constant that has no register.
                let kind = if x.fixed < 0 && x.kind == USE_ANY && s.values[x.value].op == SO_MOVI { USE_REG } else { x.kind };
                ssa_point(s, x.value, if x.late { p + 1 } else { p }, kind);
            }
            i -= 1;
        }
        var phi = s.blocks[b].phis;
        while phi >= 0 {
            let x = s.values[phi];
            if x.live && x.same < 0 { ssa_start(s, phi, from); }
            phi = x.next;
        }
    }
}

fn ssa_lowest(bits: u64) -> i64 {
    var n: i64 = 0;
    var x = bits;
    if x & 0xFFFFFFFF == 0 { n += 32; x = x >> 32; }
    if x & 0xFFFF == 0 { n += 16; x = x >> 16; }
    if x & 0xFF == 0 { n += 8; x = x >> 8; }
    while x & 1 == 0 { n += 1; x = x >> 1; }
    return n;
}

fn ssa_pred_index(s: const Ssa&, b: i64, p: i64) -> i64 {
    for k in 0..s.blocks[b].preds { if s.pred_pool[s.blocks[b].pred + k] == p { return k; } }
    return -1;
}

// ---- The scan ----

fn ssa_push(s: Ssa&, i: i64) {
    s.ra_heap.push(i);
    var at = s.ra_heap.len - 1;
    while at > 0 {
        let up = (at - 1) / 2;
        if s.ra_intervals[s.ra_heap[up]].start <= s.ra_intervals[s.ra_heap[at]].start { break; }
        let t = s.ra_heap[up]; s.ra_heap[up] = s.ra_heap[at]; s.ra_heap[at] = t;
        at = up;
    }
}

fn ssa_next(s: Ssa&) -> i64 {
    let r = s.ra_heap[0];
    let n = s.ra_heap.len - 1;
    s.ra_heap[0] = s.ra_heap[n];
    s.ra_heap.pop();
    var at: i64 = 0;
    while true {
        var c = at * 2 + 1;
        if c >= n { break; }
        if c + 1 < n && s.ra_intervals[s.ra_heap[c + 1]].start < s.ra_intervals[s.ra_heap[c]].start { c += 1; }
        if s.ra_intervals[s.ra_heap[at]].start <= s.ra_intervals[s.ra_heap[c]].start { break; }
        let t = s.ra_heap[c]; s.ra_heap[c] = s.ra_heap[at]; s.ra_heap[at] = t;
        at = c;
    }
    return r;
}

// Moves an interval's cursor to pos. Whether it is live there.
fn ssa_covers(s: Ssa&, i: i64, pos: i64) -> bool {
    var at = s.ra_intervals[i].at;
    if at < 0 { at = s.ra_intervals[i].span; }
    while at >= 0 && s.ra_spans[at].hi <= pos { at = s.ra_spans[at].next; }
    s.ra_intervals[i].at = at;
    return at >= 0 && s.ra_spans[at].lo <= pos;
}

const SSA_FAR: i64 = 4611686018427387904;

fn ssa_spans_overlap(s: const Ssa&, x: i64, y: i64) -> bool {
    var a = s.ra_intervals[x].span;
    var b = s.ra_intervals[y].span;
    while a >= 0 && b >= 0 {
        let p = s.ra_spans[a];
        let q = s.ra_spans[b];
        if p.hi <= q.lo { a = p.next; }
        else if q.hi <= p.lo { b = q.next; }
        else { return true; }
    }
    return false;
}

fn ssa_meet(s: const Ssa&, x: i64, y: i64) -> i64 {
    var a = if s.ra_intervals[x].at >= 0 { s.ra_intervals[x].at } else { s.ra_intervals[x].span };
    var b = if s.ra_intervals[y].at >= 0 { s.ra_intervals[y].at } else { s.ra_intervals[y].span };
    while a >= 0 && b >= 0 {
        let p = s.ra_spans[a];
        let q = s.ra_spans[b];
        if p.hi <= q.lo { a = p.next; }
        else if q.hi <= p.lo { b = q.next; }
        else { return max(p.lo, q.lo); }
    }
    return SSA_FAR;
}

fn ssa_lower_bound(list: const i64[:], pos: i64) -> i64 {
    var lo: i64 = 0;
    var hi = list.len;
    while lo < hi { let mid = (lo + hi) / 2; if list[mid] < pos { lo = mid + 1; } else { hi = mid; } }
    return lo;
}

// The first change of each register while an interval is live.
fn ssa_blocked(s: const Ssa&, i: i64, positions: const i64[:], masks: const u32[:], stop: u32, free: i64[32]&) {
    var span = s.ra_intervals[i].span;
    var seen: u32 = 0;
    while span >= 0 {
        let x = s.ra_spans[span];
        var k = ssa_lower_bound(positions, x.lo);
        while k < positions.len && positions[k] < x.hi {
            let fresh = masks[k] & ~seen;
            if fresh != 0 {
                for r in 0..16 { if fresh >> (r as u32) & 1 != 0 { free[r] = min(free[r], positions[k]); } }
                seen |= fresh;
                if seen & stop == stop { return; }
            }
            k += 1;
        }
        span = x.next;
    }
}

fn ssa_blocked_xmm(s: const Ssa&, i: i64, free: i64[32]&) {
    var span = s.ra_intervals[i].span;
    var seen: u16 = 0;
    while span >= 0 {
        let x = s.ra_spans[span];
        var k = ssa_lower_bound(s.ra_crossing, x.lo);
        while k < s.ra_crossing.len && s.ra_crossing[k] < x.hi {
            let fresh = s.ra_crossing_masks[k] & ~seen;
            if fresh != 0 {
                for r in 0..SSA_XMM_COUNT {
                    if fresh >> (r as u32) & 1 != 0 { free[LOC_XMM + r] = min(free[LOC_XMM + r], s.ra_crossing[k]); }
                }
                seen |= fresh;
                if seen == SSA_XMM_ALL { return; }
            }
            k += 1;
        }
        span = x.next;
    }
}

// The position at or before pos where moves can be inserted.
fn ssa_legal(s: const Ssa&, pos: i64) -> i64 {
    let c = s.ra_code[min(pos >> 2, s.ra_code.len - 1)];
    if pos & 3 != 0 && (c.clobber != 0 || c.xmm != 0) { return pos & ~3 | 1; }
    return pos & ~3;
}

// The block with a position.
fn ssa_block_at(s: const Ssa&, pos: i64) -> i64 { return s.ra_code[min(pos >> 2, s.ra_code.len - 1)].bb; }

// Where to split an interval in (lo, hi]: at the start of the least frequent block, or at hi.
fn ssa_place(s: const Ssa&, lo: i64, hi: i64) -> i64 {
    let top = ssa_legal(s, hi);
    if top <= lo { return top; }
    var best = top;
    let top_b = ssa_block_at(s, top);
    var b = top_b;
    var freq = s.blocks[b].freq;
    var steps: i64 = 0;
    var from = s.blocks[b].from;
    while from > lo && steps < 64 {
        let fb = ssa_block_at(s, from);
        let fh = s.blocks[fb].header;
        if ssa_dominates(s, fb, top_b) && (fh < 0 || ssa_inside(s, top_b, fh)) {
            let f = s.blocks[fb].freq;
            if f < freq * 0.99 { best = from; freq = f; }
        }
        if from == 0 { break; }
        b = ssa_block_at(s, from - 4);
        from = s.blocks[b].from;
        steps += 1;
    }
    return best;
}

// Goes to the start of the loop around pos if the interval comes into the loop and the loop reads it at most twice until
// pos, so that it can stay in its slot in there: reading that costs less than a load on each way back.
fn ssa_leave_loops(s: const Ssa&, i: i64, pos: i64) -> i64 {
    var at = pos;
    var h = s.blocks[ssa_block_at(s, pos)].header;
    while h >= 0 {
        let from = s.blocks[h].from;
        if from <= s.ra_intervals[i].start || from > at { break; }
        var uses: i64 = 0;
        var p = s.ra_intervals[i].point;
        while p >= 0 && s.ra_points[p].pos < at {
            if s.ra_points[p].pos >= from { uses += if s.ra_points[p].kind == USE_ANY { 1 } else { 3 }; }
            p = s.ra_points[p].next;
        }
        if uses > 2 { break; }
        at = from;
        h = s.blocks[h].outer;
    }
    return at;
}

// Where an interval that loses its register at pos goes to its slot: at the start of the least frequent block since its
// last use. At the start of a loop this saves the loads on the way back.
fn ssa_leave_at(s: const Ssa&, i: i64, before: i64) -> i64 {
    let pos = ssa_leave_loops(s, i, before);
    var lo = s.ra_intervals[i].start;
    var p = s.ra_intervals[i].point;
    while p >= 0 && s.ra_points[p].pos <= pos { lo = max(lo, s.ra_points[p].pos); p = s.ra_points[p].next; }
    var best = pos;
    let end_b = ssa_block_at(s, pos);
    var freq = 1.0e300;
    var at = pos;
    for _ in 0..64 {
        let b = ssa_block_at(s, at);
        at = s.blocks[b].from;
        if at <= lo { break; }
        let bh = s.blocks[b].header;
        if ssa_dominates(s, b, end_b) && (bh < 0 || ssa_inside(s, end_b, bh)) {
            if s.blocks[b].freq < freq { best = at; freq = s.blocks[b].freq; }
        }
        at -= 4;
    }
    return best;
}

// Cuts an interval at pos and returns the later part.
fn ssa_split(s: Ssa&, i: i64, pos: i64) -> i64 {
    s.ra_change = 0;
    let n = s.ra_intervals.len;
    var x = SsaInterval { value: s.ra_intervals[i].value, end: s.ra_intervals[i].end, next: s.ra_intervals[i].next, .. };
    var span = s.ra_intervals[i].span;
    var before: i64 = -1;
    while span >= 0 && s.ra_spans[span].hi <= pos { before = span; span = s.ra_spans[span].next; }
    if span >= 0 && s.ra_spans[span].lo < pos {
        s.ra_spans.push(SsaSpan { lo: pos as! i32, hi: s.ra_spans[span].hi, next: s.ra_spans[span].next });
        s.ra_spans[span].hi = pos as! i32;
        s.ra_spans[span].next = -1;
        x.span = (s.ra_spans.len - 1) as! i32;
        s.ra_intervals[i].end = pos as! i32;
    } else {
        x.span = span;
        if before >= 0 { s.ra_spans[before].next = -1; s.ra_intervals[i].end = s.ra_spans[before].hi; }
    }
    x.start = s.ra_spans[x.span].lo;
    var point = s.ra_intervals[i].point;
    before = -1;
    while point >= 0 && s.ra_points[point].pos < pos { before = point; point = s.ra_points[point].next; }
    x.point = point;
    if before >= 0 { s.ra_points[before].next = -1; } else { s.ra_intervals[i].point = -1; }
    s.ra_intervals[i].at = -1;
    s.ra_intervals[i].next = n as! i32;
    s.ra_intervals.push(x);
    return n;
}

fn ssa_next_point(s: const Ssa&, i: i64, pos: i64, kind: u8) -> i64 {
    var p = s.ra_intervals[i].point;
    while p >= 0 {
        if s.ra_points[p].pos >= pos && s.ra_points[p].kind >= kind { return s.ra_points[p].pos; }
        p = s.ra_points[p].next;
    }
    return SSA_FAR;
}

// Whether the instruction at pos reads an operand out of register r after the moves at its position 4i + 1. Operands with
// a fixed place are part of those moves. The allocator has already forgotten the intervals that end with the instruction.
fn ssa_read_from(s: const Ssa&, pos: i64, r: i64) -> bool {
    if pos & 3 != 1 { return false; }
    let c = s.ra_code[pos >> 2];
    for u in c.uses..c.uses + c.uses_len {
        let x = s.ra_uses[u];
        if x.fixed < 0 && ssa_loc(s, x.value, pos & ~3) == r { return true; }
    }
    return false;
}

// Finds a free XMM register (preferring high XMM11..XMM0) for interval x over [lo, hi), or -1.
fn ssa_bare_xmm_free(s: const Ssa&, x: i64, lo: i64, hi: i64, avoid: i64) -> i64 {
    if lo >= hi { return -1; }
    var blocked: u16 = 0;
    var sp = s.ra_intervals[x].span;
    while sp >= 0 {
        let sx = s.ra_spans[sp];
        if (sx.hi as i64) > lo && (sx.lo as i64) < hi {
            let slo = max(sx.lo as i64, lo);
            let shi = min(sx.hi as i64, hi);
            var k = ssa_lower_bound(s.ra_crossing, slo);
            while k < s.ra_crossing.len && s.ra_crossing[k] < shi {
                blocked |= s.ra_crossing_masks[k];
                if blocked == SSA_XMM_ALL { return -1; }
                k += 1;
            }
        }
        sp = sx.next;
    }
    var r = SSA_XMM_COUNT - 1;
    while r >= 0 {
        let xr = LOC_XMM + r;
        if xr != avoid && ((blocked >> (r as u32)) & 1) == 0 && s.ra_active[xr] < 0 && !ssa_read_from(s, lo, xr) {
            var ok = true;
            for y in s.ra_inactive {
                if s.ra_intervals[y].reg == xr && (s.ra_intervals[y].start as i64) < hi && (s.ra_intervals[y].end as i64) > lo {
                    ok = false;
                    break;
                }
            }
            if ok { return xr; }
        }
        r -= 1;
    }
    return -1;
}

// Leaves an interval in its slot until an instruction needs it in a register.
fn ssa_spill(s: Ssa&, i: i64, after: i64 = 0, avoid: i64 = -1) {
    let start = max(s.ra_intervals[i].start as i64, after);
    s.ra_intervals[i].reg = -1;
    let need = ssa_next_point(s, i, s.ra_intervals[i].start, USE_REG);
    if need != SSA_FAR {
        let at = ssa_place(s, start, need);
        if at <= start { s.failed = true; return; }
        ssa_push(s, ssa_split(s, i, at));
    }
    let v = s.ra_intervals[i].value;
    if s.ra_part > 0 && !ssa_on_stack(s, v) && s.values[v].ty == ST_INT && s.values[v].op != SO_MOVI
        && (s.ra_first[v] != i || s.values[v].op == SO_PHI) && s.ra_intervals[i].start >= s.ra_scan_pos {
        let cut = s.blocks[s.ra_layout[s.ra_part]].from;
        if (s.ra_intervals[i].start as i64) < cut
            && (s.ra_intervals[i].point < 0 || (s.ra_points[s.ra_intervals[i].point].pos as i64) >= cut) {
            let xr = ssa_bare_xmm_free(s, i, s.ra_intervals[i].start as i64, min(s.ra_intervals[i].end as i64, cut), avoid);
            if xr >= 0 {
                if (s.ra_intervals[i].end as i64) > cut { ssa_push(s, ssa_split(s, i, cut)); }
                ssa_assign(s, i, xr, SSA_FAR);
                return;
            }
        }
    }
    if s.values[v].ty == ST_INT && s.values[v].op != SO_MOVI && s.ra_first[v] != i
        && s.ra_intervals[i].point < 0 && s.ra_intervals[i].start >= s.ra_scan_pos
        && (s.ra_intervals[i].next >= 0 || s.blocks[ssa_block_at(s, s.ra_intervals[i].end - 1)].depth > 0) {
        var prev = s.ra_first[v];
        while prev >= 0 && s.ra_intervals[prev].next != i { prev = s.ra_intervals[prev].next; }
        if prev >= 0 && s.ra_intervals[prev].reg >= 0 {
            var xfree: i64[32] = [SSA_FAR; 32];
            ssa_blocked_xmm(s, i, xfree);
            for r in 0..SSA_XMM_COUNT {
                let xr = LOC_XMM + r;
                if xr == avoid || xfree[xr] < s.ra_intervals[i].end || s.ra_active[xr] >= 0 { continue; }
                if ssa_read_from(s, s.ra_intervals[i].start, xr) { continue; }
                var ok = true;
                for x in s.ra_inactive {
                    if s.ra_intervals[x].reg == xr && ssa_meet(s, i, x) != SSA_FAR { ok = false; break; }
                }
                if ok { ssa_assign(s, i, xr, SSA_FAR); return; }
            }
        }
    }
    if s.ra_part > 0 && !ssa_on_stack(s, v) && s.values[v].op != SO_MOVI
        && s.ra_intervals[i].start < s.blocks[s.ra_layout[s.ra_part]].from {
        s.marks[ssa_block_at(s, s.ra_intervals[i].start)] = 1;
    }
}

fn ssa_weight(s: const Ssa&, i: i64) -> f64 {
    var w = 0.0;
    var p = s.ra_intervals[i].point;
    var n: i64 = 0;
    while p >= 0 && n < 1024 { w += s.blocks[ssa_block_at(s, s.ra_points[p].pos)].freq; p = s.ra_points[p].next; n += 1; }
    return w;
}

fn ssa_hint(s: const Ssa&, i: i64, free: const i64[32]&) -> i64 {
    let v = s.ra_intervals[i].value;
    let x = s.values[v];
    let end: i64 = s.ra_intervals[i].end;
    // The register of the part before, or where the value comes from.
    if s.ra_first[v] != i {
        var p = s.ra_first[v];
        while p >= 0 && p != i {
            let r = s.ra_intervals[p].reg;
            if r >= 0 && free[r] >= end { return r; }
            p = s.ra_intervals[p].next;
        }
    }
    if x.op == SO_PHI {
        for k in 0..x.b {
            let a = s.args[x.a + k];
            if a < 0 || s.values[a].op == SO_CONST { continue; }
            let r = ssa_last_reg(s, a);
            if r >= 0 && free[r] >= end { return r; }
        }
    }
    // The register that the last use wants.
    let c = s.ra_code[min((end - 1) >> 2, s.ra_code.len - 1)];
    for u in c.uses..c.uses + c.uses_len {
        let r = s.ra_uses[u].fixed;
        if s.ra_uses[u].value == v && r >= 0 && r < 32 && free[r] >= end { return r; }
    }
    let at = s.ra_at[v];
    if at >= 0 && s.ra_intervals[i].start >> 2 == at {
        let d = s.ra_code[at];
        for k in d.defs..d.defs + d.defs_len {
            let r = s.ra_defs[k].fixed;
            if s.ra_defs[k].value == v && r >= 0 && r < 32 && free[r] >= end { return r; }
        }
    }
    // A phi that takes this value, then the first operand.
    let phi = x.hint;
    if phi >= 0 {
        let r = ssa_last_reg(s, phi);
        if r >= 0 && free[r] >= end { return r; }
    }
    if at >= 0 && s.ra_intervals[i].start >> 2 == at {
        let d = s.ra_code[at];
        // Either operand, if their order does not matter.
        let either = d.op == 0x6A || d.op == 0x6C || d.op >= 0x71 && d.op <= 0x73 || d.op == 0x7C || d.op == 0x7E || d.op >= 0x83 && d.op <= 0x85;
        for k in 0..min(d.uses_len as i64, if either { 2 } else { 1 }) {
            let r = ssa_last_reg(s, s.ra_uses[d.uses + k].value);
            if r >= 0 && free[r] >= end { return r; }
        }
    }
    return -1;
}

fn ssa_last_reg(s: const Ssa&, v: i64) -> i64 {
    var i = s.ra_first[v];
    var r: i64 = -1;
    while i >= 0 { if s.ra_intervals[i].reg >= 0 { r = s.ra_intervals[i].reg; } i = s.ra_intervals[i].next; }
    return r;
}

// Brings the intervals in registers to a position. ra_change is the next one where that does something.
fn ssa_advance(s: Ssa&, start: i64) {
    var change = SSA_FAR;
    for r in 0..32 {
        let x = s.ra_active[r];
        if x < 0 { continue; }
        if s.ra_intervals[x].end <= start { s.ra_active[r] = -1; }
        else if ssa_covers(s, x, start) { change = min(change, s.ra_spans[s.ra_intervals[x].at].hi as i64); }
        else { s.ra_active[r] = -1; s.ra_inactive.push(x); }
    }
    var k: i64 = 0;
    while k < s.ra_inactive.len {
        let x = s.ra_inactive[k];
        let done = s.ra_intervals[x].end <= start;
        if done || ssa_covers(s, x, start) {
            if !done {
                s.ra_active[s.ra_intervals[x].reg] = x;
                change = min(change, s.ra_spans[s.ra_intervals[x].at].hi as i64);
            }
            s.ra_inactive[k] = s.ra_inactive[s.ra_inactive.len - 1];
            s.ra_inactive.pop();
        } else {
            if s.ra_intervals[x].at >= 0 { change = min(change, s.ra_spans[s.ra_intervals[x].at].lo as i64); }
            k += 1;
        }
    }
    s.ra_change = change;
}

fn ssa_allocate(s: Ssa&) {
    s.ra_heap.clear();
    s.ra_inactive.clear();
    s.ra_used = 0;
    for r in 0..32 { s.ra_active[r] = -1; }
    s.ra_clobbers.clear(); s.ra_masks.clear();
    s.ra_strong.clear(); s.ra_strong_masks.clear();
    s.ra_crossing.clear(); s.ra_crossing_masks.clear();
    s.ra_weight.clear();
    var weight = 0.0;
    for c, i in s.ra_code {
        if c.clobber != 0 {
            s.ra_clobbers.push(i * 4 + 1);
            s.ra_masks.push(c.clobber);
            s.ra_weight.push(weight);
            if c.op == SO_CALL { weight += s.blocks[c.bb].freq; }
            if c.clobber & s.pres != 0 { s.ra_strong.push(i * 4 + 1); s.ra_strong_masks.push(c.clobber & s.pres); }
        }
        if c.xmm != 0 { s.ra_crossing.push(i * 4 + 1); s.ra_crossing_masks.push(c.xmm); }
    }
    s.ra_weight.push(weight);
    s.ra_frame_freq = s.blocks[0].freq;
    s.marks.clear();
    if s.ra_part > 0 {
        s.marks.resize(s.blocks.len, 0);
        let cut = s.blocks[s.ra_layout[s.ra_part]].from;
        var ff = 0.0;
        for k in s.ra_part..s.ra_layout.len {
            let b = s.ra_layout[k];
            for j in 0..s.blocks[b].preds {
                let p = s.pred_pool[s.blocks[b].pred + j];
                if !ssa_reaches(s, p, b) { continue; }
                if s.blocks[p].from < cut { ff += min(s.blocks[p].freq, s.blocks[b].freq); }
            }
        }
        s.ra_frame_freq = min(max(ff, 0.05), s.blocks[0].freq);
    }
    // The intervals in order of their start. The heap only has the parts that come later.
    s.ra_queue.clear();
    for x, i in s.ra_intervals { s.ra_queue.push((x.start as i64) << 32 | i); }
    sort(s.ra_queue[..]);
    var queued: i64 = 0;
    s.ra_change = 0;
    while (queued < s.ra_queue.len || s.ra_heap.len > 0) && !s.failed {
        var i: i64 = 0;
        if s.ra_heap.len == 0 || queued < s.ra_queue.len && s.ra_queue[queued] >> 32 <= s.ra_intervals[s.ra_heap[0]].start {
            i = s.ra_queue[queued] & 0xFFFFFFFF;
            queued += 1;
        } else { i = ssa_next(s); }
        let start = s.ra_intervals[i].start;
        s.ra_scan_pos = start;
        let v = s.ra_intervals[i].value;
        if start >= s.ra_change { ssa_advance(s, start); }
        // A parameter that came on the stack is in its slot already.
        // If it is read inside a non-rare loop block, split before the outermost enclosing loop so
        // the allocator can hoist the load out of the loop into a register.
        if ssa_on_stack(s, v) && s.ra_first[v] == i {
            if s.values[v].ty == ST_INT {
                let need = ssa_next_point(s, i, start, USE_REG);
                var hot = SSA_FAR;
                var hot_b: i64 = -1;
                var p = s.ra_intervals[i].point;
                while p >= 0 {
                    let pos = s.ra_points[p].pos;
                    if pos >= need { break; }
                    let pb = ssa_block_at(s, pos);
                    if s.blocks[pb].depth > 0 && !ssa_rare(s, pb) { hot = pos; hot_b = pb; break; }
                    p = s.ra_points[p].next;
                }
                if hot < need && hot_b >= 0 {
                    var h = s.blocks[hot_b].header;
                    while h >= 0 && s.blocks[h].outer >= 0 && s.blocks[s.blocks[h].outer].from > start {
                        h = s.blocks[h].outer;
                    }
                    let target = if h >= 0 && s.blocks[h].from > start { s.blocks[h].from } else { hot };
                    s.ra_intervals[i].reg = -1;
                    let at = ssa_place(s, start, target);
                    if at > start { ssa_push(s, ssa_split(s, i, at)); continue; }
                }
            }
            ssa_spill(s, i);
            continue;
        }
        if s.values[v].ty != ST_INT { ssa_try_xmm(s, i); }
        else { ssa_try_int(s, i); }
    }
    // A part without a use that ends in the slot can be there from its start.
    // Do not downgrade bare-prefix register intervals to stack slots, as that forces a stack frame on the fast path.
    let bare_cut: i64 = if s.ra_part > 0 { s.blocks[s.ra_layout[s.ra_part]].from } else { -1 };
    for v in 0..s.ra_first.len {
        if s.ra_first[v] < 0 || s.values[v].op == SO_MOVI { continue; }
        var last: i64 = -1; // of the parts with a register that something uses
        var i = s.ra_first[v];
        while i >= 0 {
            let x = s.ra_intervals[i];
            if x.reg >= 0 && (x.point >= 0 || x.next < 0 || s.ra_intervals[x.next].start != x.end) { last = i; }
            else if x.next >= 0 && s.ra_intervals[x.next].reg < 0 {
                var k = if last >= 0 { s.ra_intervals[last].next } else { s.ra_first[v] };
                while k != x.next {
                    if !(bare_cut > 0 && (s.ra_intervals[k].start as i64) < bare_cut) { s.ra_intervals[k].reg = -1; }
                    k = s.ra_intervals[k].next;
                }
            }
            i = x.next;
        }
    }
    // Coalesce dead-gap / prefix spill intervals into the adjacent GPR when that GPR is completely
    // free and unclobbered across [cur.start, cur.end), eliminating backedge spill-reload loops.
    for v in 0..s.ra_first.len {
        if s.ra_first[v] < 0 || s.values[v].op == SO_MOVI || ssa_on_stack(s, v) { continue; }
        var prev: i64 = -1;
        var cur = s.ra_first[v];
        while cur >= 0 {
            let nxt = s.ra_intervals[cur].next;
            let cx = s.ra_intervals[cur];
            if nxt >= 0 && cx.point < 0 && cx.start >= 4 && cx.end == s.ra_intervals[nxt].start {
                let r = s.ra_intervals[nxt].reg;
                let same_gap = prev >= 0 && s.ra_intervals[prev].reg == r && s.ra_intervals[prev].end == cx.start && cx.reg != r;
                let prefix_spill = cx.reg < 0 && (prev < 0 || (s.ra_intervals[prev].reg >= 0 && s.ra_intervals[prev].end == cx.start));
                if r >= 0 && r < 16 && (same_gap || prefix_spill)
                    && !(bare_cut > 0 && (s.pres >> (r as u32)) & 1 != 0 && cx.start < bare_cut && ssa_block_at(s, cx.start as i64) != ssa_block_at(s, s.ra_intervals[nxt].start as i64)) {
                    var free_r = true;
                    var ck = ssa_lower_bound(s.ra_clobbers[..], cx.start as i64);
                    while ck < s.ra_clobbers.len && s.ra_clobbers[ck] < (cx.end as i64) {
                        if (s.ra_masks[ck] >> (r as u32)) & 1 != 0 { free_r = false; break; }
                        ck += 1;
                    }
                    if free_r && s.ra_strong.len > 0 {
                        var sk = ssa_lower_bound(s.ra_strong[..], cx.start as i64);
                        while sk < s.ra_strong.len && s.ra_strong[sk] < (cx.end as i64) {
                            if (s.ra_strong_masks[sk] >> (r as u32)) & 1 != 0 { free_r = false; break; }
                            sk += 1;
                        }
                    }
                    if free_r {
                        for other, oi in s.ra_intervals {
                            if other.reg == r && other.value != cx.value
                                && other.start < cx.end && other.end > cx.start
                                && ssa_spans_overlap(s, cur, oi) {
                                free_r = false;
                                break;
                            }
                        }
                    }
                    if free_r { s.ra_intervals[cur].reg = r; }
                }
            }
            prev = cur;
            cur = nxt;
        }
    }
    // Split off a hot tail of a dead interval (spilled, XMM-spilled, or evicted GPR) back into an
    // adjacent GPR `r` when `r` is completely free and unclobbered across the tail and the weighted
    // edge-move cost strictly drops (e.g. a loop-latch block after cold side-paths that evict `r`).
    let words = s.ra_words;
    if words > 0 {
        for _ in 0..2 {
            var changed = false;
            for v in 0..s.ra_first.len {
                let g = s.ra_global[v];
                if g < 0 || s.ra_first[v] < 0 || s.values[v].ty != ST_INT
                    || s.values[v].op == SO_MOVI || ssa_on_stack(s, v) { continue; }
                var prev: i64 = -1;
                var cur = s.ra_first[v];
                while cur >= 0 {
                    let nxt = s.ra_intervals[cur].next;
                    let cx = s.ra_intervals[cur];
                    if cx.start >= 4 && cx.end - cx.start >= 4 {
                        var last_pt: i64 = -1;
                        var pt = cx.point;
                        while pt >= 0 { last_pt = s.ra_points[pt].pos as i64; pt = s.ra_points[pt].next; }
                        var cands: i64[2] = [-1; 2];
                        var ncands: i64 = 0;
                        if prev >= 0 {
                            let pr = s.ra_intervals[prev].reg as i64;
                            if pr >= 0 && pr < 16 && pr != (cx.reg as i64) { cands[ncands] = pr; ncands += 1; }
                        }
                        if nxt >= 0 {
                            let nr = s.ra_intervals[nxt].reg as i64;
                            if nr >= 0 && nr < 16 && nr != (cx.reg as i64) && (ncands == 0 || cands[0] != nr) {
                                cands[ncands] = nr;
                                ncands += 1;
                            }
                        }
                        var did = false;
                        for ci in 0..ncands {
                            let r = cands[ci];
                            if (((s.vol | s.ra_used) >> (r as u32)) & 1) == 0 { continue; }
                            var max_hi: i64 = max(cx.start as i64, last_pt + 1);
                            var ck = ssa_lower_bound(s.ra_clobbers[..], cx.start as i64);
                            while ck < s.ra_clobbers.len && s.ra_clobbers[ck] < (cx.end as i64) {
                                if (s.ra_masks[ck] >> (r as u32)) & 1 != 0 {
                                    max_hi = max(max_hi, s.ra_clobbers[ck] + 1);
                                    if max_hi >= (cx.end as i64) { break; }
                                }
                                ck += 1;
                            }
                            if max_hi < (cx.end as i64) && s.ra_strong.len > 0 {
                                var sk = ssa_lower_bound(s.ra_strong[..], cx.start as i64);
                                while sk < s.ra_strong.len && s.ra_strong[sk] < (cx.end as i64) {
                                    if (s.ra_strong_masks[sk] >> (r as u32)) & 1 != 0 {
                                        max_hi = max(max_hi, s.ra_strong[sk] + 1);
                                        if max_hi >= (cx.end as i64) { break; }
                                    }
                                    sk += 1;
                                }
                            }
                            if max_hi < (cx.end as i64) {
                                for other in s.ra_intervals {
                                    if other.reg == r && other.value != cx.value
                                        && other.start < cx.end && other.end > cx.start {
                                        var osp = other.span;
                                        while osp >= 0 {
                                            let osx = s.ra_spans[osp];
                                            if (osx.lo as i64) >= (cx.end as i64) { break; }
                                            if (osx.hi as i64) > (cx.start as i64) {
                                                max_hi = max(max_hi, osx.hi as i64);
                                                if max_hi >= (cx.end as i64) { break; }
                                            }
                                            osp = osx.next;
                                        }
                                        if max_hi >= (cx.end as i64) { break; }
                                    }
                                }
                            }
                            let end_b = ssa_block_at(s, (cx.end as i64) - 1);
                            if max_hi < (cx.end as i64) && s.blocks[end_b].to == (cx.end as i64) {
                                // Find the earliest block boundary >= max_hi inside [cx.start, cx.end).
                                var split_at: i64 = -1;
                                if max_hi <= (cx.start as i64) {
                                    let start_b = ssa_block_at(s, cx.start as i64);
                                    if s.blocks[start_b].from == (cx.start as i64) { split_at = cx.start as i64; }
                                } else {
                                    var bi = end_b;
                                    while bi >= 0 && s.blocks[bi].from >= max_hi {
                                        split_at = s.blocks[bi].from;
                                        if split_at <= (cx.start as i64) { split_at = -1; break; }
                                        let prev_bi = ssa_block_at(s, split_at - 4);
                                        if prev_bi == bi { break; }
                                        bi = prev_bi;
                                    }
                                }
                                // Match the exact tail start that ssa_split will produce.
                                var tail_start: i64 = -1;
                                if split_at == (cx.start as i64) {
                                    tail_start = cx.start as i64;
                                } else if split_at > (cx.start as i64) && split_at < (cx.end as i64) {
                                    var sp = cx.span;
                                    while sp >= 0 && (s.ra_spans[sp].hi as i64) <= split_at { sp = s.ra_spans[sp].next; }
                                    if sp >= 0 {
                                        let ts = max(split_at, s.ra_spans[sp].lo as i64);
                                        if ts < (cx.end as i64) && s.blocks[ssa_block_at(s, ts)].from == ts {
                                            tail_start = ts;
                                        }
                                    }
                                }
                                if tail_start >= (cx.start as i64) && tail_start < (cx.end as i64)
                                    && !(bare_cut > 0 && ((s.pres >> (r as u32)) & 1) != 0 && tail_start < bare_cut) {
                                    let old_loc: i64 = if cx.reg >= 0 { cx.reg as i64 } else { LOC_SLOT + v };
                                    var delta = 0.0;
                                    var pos = tail_start;
                                    while pos < (cx.end as i64) {
                                        let b = ssa_block_at(s, pos);
                                        let b_to = s.blocks[b].to;
                                        if b_to <= pos { break; }
                                        if ssa_bit(s.ra_live_in[b * words..], g) {
                                            for k in 0..s.blocks[b].preds {
                                                let p = s.pred_pool[s.blocks[b].pred + k];
                                                if !ssa_reaches(s, p, b) { continue; }
                                                let p_end = s.blocks[p].to - 1;
                                                if p_end >= tail_start && p_end < (cx.end as i64) { continue; }
                                                let single = ssa_succ_count(s, p) == 1;
                                                let ef = s.blocks[if single { p } else { b }].freq;
                                                let ploc = ssa_loc(s, v, p_end);
                                                let c_new = if ploc == r { 0.0 } else if ploc >= 0 && ploc < 16 { 1.0 } else { 1.5 };
                                                let c_old = if ploc == old_loc { 0.0 } else if ploc >= 0 && ploc < 16 && old_loc >= 0 && old_loc < 16 { 1.0 } else { 1.5 };
                                                delta += ef * (c_new - c_old);
                                            }
                                        }
                                        let out_v = ssa_leaves(s, b, v);
                                        let sc = ssa_succ_count(s, b);
                                        for k in 0..sc {
                                            let t = ssa_succ(s, b, k);
                                            let t_from = s.blocks[t].from;
                                            let ef = s.blocks[if sc == 1 { b } else { t }].freq;
                                            let t_in_tail = t_from >= tail_start && t_from < (cx.end as i64);
                                            if !t_in_tail && out_v && ssa_bit(s.ra_live_in[t * words..], g) {
                                                let tloc = ssa_loc(s, v, t_from);
                                                let c_new = if tloc == r { 0.0 } else if tloc >= 0 && tloc < 16 { 1.0 } else { 1.5 };
                                                let c_old = if tloc == old_loc { 0.0 } else if tloc >= 0 && tloc < 16 && old_loc >= 0 && old_loc < 16 { 1.0 } else { 1.5 };
                                                delta += ef * (c_new - c_old);
                                            }
                                            var phi = s.blocks[t].phis;
                                            if phi >= 0 {
                                                let pi = ssa_pred_index(s, t, b);
                                                while phi >= 0 {
                                                    let px = s.values[phi];
                                                    if px.live && px.same < 0 && pi >= 0 && s.args[px.a + pi] == v {
                                                        let tloc = ssa_loc(s, phi, t_from);
                                                        let c_new = if tloc == r { 0.0 } else if tloc >= 0 && tloc < 16 { 1.0 } else { 1.5 };
                                                        let c_old = if tloc == old_loc { 0.0 } else if tloc >= 0 && tloc < 16 && old_loc >= 0 && old_loc < 16 { 1.0 } else { 1.5 };
                                                        delta += ef * (c_new - c_old);
                                                    }
                                                    phi = px.next;
                                                }
                                            }
                                        }
                                        pos = b_to;
                                    }
                                    if delta < -0.01 {
                                        if split_at == (cx.start as i64) {
                                            s.ra_intervals[cur].reg = r as! i32;
                                            prev = cur;
                                        } else {
                                            let tail = ssa_split(s, cur, split_at);
                                            s.ra_intervals[tail].reg = r as! i32;
                                            prev = tail;
                                        }
                                        changed = true;
                                        did = true;
                                        break;
                                    }
                                }
                            }
                            // Symmetric head-split: recover dead head blocks (e.g. a post-body loop latch at cx.start)
                            // back into adjacent GPR `r` when `r` is free and unclobbered across [cx.start, head_end).
                            let start_b = ssa_block_at(s, cx.start as i64);
                            if s.blocks[start_b].from == (cx.start as i64)
                                && !(bare_cut > 0 && ((s.pres >> (r as u32)) & 1) != 0 && (cx.start as i64) < bare_cut) {
                                var min_lo: i64 = cx.end as i64;
                                if cx.point >= 0 { min_lo = min(min_lo, s.ra_points[cx.point].pos as i64); }
                                var hck = ssa_lower_bound(s.ra_clobbers[..], cx.start as i64);
                                while hck < s.ra_clobbers.len && s.ra_clobbers[hck] < min_lo {
                                    if (s.ra_masks[hck] >> (r as u32)) & 1 != 0 { min_lo = s.ra_clobbers[hck]; break; }
                                    hck += 1;
                                }
                                if min_lo > (cx.start as i64) && s.ra_strong.len > 0 {
                                    var hsk = ssa_lower_bound(s.ra_strong[..], cx.start as i64);
                                    while hsk < s.ra_strong.len && s.ra_strong[hsk] < min_lo {
                                        if (s.ra_strong_masks[hsk] >> (r as u32)) & 1 != 0 { min_lo = s.ra_strong[hsk]; break; }
                                        hsk += 1;
                                    }
                                }
                                if min_lo > (cx.start as i64) {
                                    for other in s.ra_intervals {
                                        if other.reg == r && other.value != cx.value
                                            && other.start < min_lo && other.end > cx.start {
                                            var osp = other.span;
                                            while osp >= 0 {
                                                let osx = s.ra_spans[osp];
                                                if (osx.lo as i64) >= min_lo { break; }
                                                if (osx.hi as i64) > (cx.start as i64) {
                                                    min_lo = min(min_lo, max(osx.lo as i64, cx.start as i64));
                                                    break;
                                                }
                                                osp = osx.next;
                                            }
                                            if min_lo <= (cx.start as i64) { break; }
                                        }
                                    }
                                }
                                var head_end: i64 = cx.start as i64;
                                if min_lo > (cx.start as i64) {
                                    var pos = cx.start as i64;
                                    while pos < min_lo {
                                        let b = ssa_block_at(s, pos);
                                        let b_to = s.blocks[b].to;
                                        if b_to <= pos || b_to > min_lo { break; }
                                        head_end = b_to;
                                        pos = b_to;
                                    }
                                }
                                if head_end > (cx.start as i64) && head_end < (cx.end as i64) {
                                    var sp = cx.span;
                                    while sp >= 0 && (s.ra_spans[sp].hi as i64) <= head_end { sp = s.ra_spans[sp].next; }
                                    var rest_ok = false;
                                    if sp >= 0 {
                                        let rl = max(head_end, s.ra_spans[sp].lo as i64);
                                        if rl < (cx.end as i64) && s.blocks[ssa_block_at(s, rl)].from == rl { rest_ok = true; }
                                    }
                                    if rest_ok {
                                        let old_loc: i64 = if cx.reg >= 0 { cx.reg as i64 } else { LOC_SLOT + v };
                                        var delta = 0.0;
                                        var pos = cx.start as i64;
                                        while pos < head_end {
                                            let b = ssa_block_at(s, pos);
                                            let b_to = s.blocks[b].to;
                                            if b_to <= pos { break; }
                                            if ssa_bit(s.ra_live_in[b * words..], g) {
                                                for k in 0..s.blocks[b].preds {
                                                    let p = s.pred_pool[s.blocks[b].pred + k];
                                                    if !ssa_reaches(s, p, b) { continue; }
                                                    let p_end = s.blocks[p].to - 1;
                                                    if p_end >= (cx.start as i64) && p_end < head_end { continue; }
                                                    let single = ssa_succ_count(s, p) == 1;
                                                    let ef = s.blocks[if single { p } else { b }].freq;
                                                    let ploc = ssa_loc(s, v, p_end);
                                                    let c_new = if ploc == r { 0.0 } else if ploc >= 0 && ploc < 16 { 1.0 } else { 1.5 };
                                                    let c_old = if ploc == old_loc { 0.0 } else if ploc >= 0 && ploc < 16 && old_loc >= 0 && old_loc < 16 { 1.0 } else { 1.5 };
                                                    delta += ef * (c_new - c_old);
                                                }
                                            }
                                            let out_v = ssa_leaves(s, b, v);
                                            let sc = ssa_succ_count(s, b);
                                            for k in 0..sc {
                                                let t = ssa_succ(s, b, k);
                                                let t_from = s.blocks[t].from;
                                                let ef = s.blocks[if sc == 1 { b } else { t }].freq;
                                                let t_in_head = t_from >= (cx.start as i64) && t_from < head_end;
                                                if !t_in_head && out_v && ssa_bit(s.ra_live_in[t * words..], g) {
                                                    let tloc = ssa_loc(s, v, t_from);
                                                    let c_new = if tloc == r { 0.0 } else if tloc >= 0 && tloc < 16 { 1.0 } else { 1.5 };
                                                    let c_old = if tloc == old_loc { 0.0 } else if tloc >= 0 && tloc < 16 && old_loc >= 0 && old_loc < 16 { 1.0 } else { 1.5 };
                                                    delta += ef * (c_new - c_old);
                                                }
                                                var phi = s.blocks[t].phis;
                                                if phi >= 0 {
                                                    let pi = ssa_pred_index(s, t, b);
                                                    while phi >= 0 {
                                                        let px = s.values[phi];
                                                        if px.live && px.same < 0 && pi >= 0 && s.args[px.a + pi] == v {
                                                            let tloc = ssa_loc(s, phi, t_from);
                                                            let c_new = if tloc == r { 0.0 } else if tloc >= 0 && tloc < 16 { 1.0 } else { 1.5 };
                                                            let c_old = if tloc == old_loc { 0.0 } else if tloc >= 0 && tloc < 16 && old_loc >= 0 && old_loc < 16 { 1.0 } else { 1.5 };
                                                            delta += ef * (c_new - c_old);
                                                        }
                                                        phi = px.next;
                                                    }
                                                }
                                            }
                                            pos = b_to;
                                        }
                                        if delta < -0.01 {
                                            let rest = ssa_split(s, cur, head_end);
                                            s.ra_intervals[rest].reg = cx.reg;
                                            s.ra_intervals[cur].reg = r as! i32;
                                            prev = rest;
                                            changed = true;
                                            did = true;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if did { cur = nxt; continue; }
                    }
                    prev = cur;
                    cur = nxt;
                }
            }
            if !changed { break; }
        }
    }
}

fn ssa_assign(s: Ssa&, i: i64, r: i64, free: i64) {
    let end = s.ra_intervals[i].end;
    let start = s.ra_intervals[i].start;
    if free < end {
        // Split between the last use before the register is lost and that point.
        var last = start;
        var p = s.ra_intervals[i].point;
        while p >= 0 && s.ra_points[p].pos < free { last = max(last, s.ra_points[p].pos); p = s.ra_points[p].next; }
        let raw_at = ssa_place(s, max(last, start), free);
        let at = if raw_at > start { ssa_leave_loops(s, i, raw_at) } else { raw_at };
        if at <= start { s.failed = true; return; }
        ssa_push(s, ssa_split(s, i, at));
    }
    s.ra_intervals[i].reg = r as! i32;
    s.ra_active[r] = i;
    s.ra_change = min(s.ra_change, s.ra_spans[s.ra_intervals[i].span].hi as i64);
    if r < 16 && s.pres >> (r as u32) & 1 != 0 {
        s.ra_used |= (1 as u32) << (r as u32);
        if s.ra_part > 0 && start < s.blocks[s.ra_layout[s.ra_part]].from {
            s.marks[ssa_block_at(s, start)] = 1;
        }
    }
}

fn ssa_in_loop(s: const Ssa&, i: i64) -> bool {
    var p = s.ra_intervals[i].point;
    var n: i64 = 0;
    while p >= 0 && n < 1024 {
        if s.blocks[ssa_block_at(s, s.ra_points[p].pos)].depth > 0 { return true; }
        p = s.ra_points[p].next;
        n += 1;
    }
    return false;
}

// 0 if not used in loop h, 1 if only USE_ANY in h, 2 if any USE_REG in h.
fn ssa_used_in_loop(s: const Ssa&, i: i64, h: i64) -> i64 {
    let from = s.blocks[h].from;
    var best: i64 = 0;
    var p = s.ra_intervals[i].point;
    while p >= 0 {
        let pos = s.ra_points[p].pos;
        if pos >= from && ssa_inside(s, ssa_block_at(s, pos), h) {
            if s.ra_points[p].kind == USE_REG { return 2; }
            best = 1;
        }
        p = s.ra_points[p].next;
    }
    return best;
}

fn ssa_try_int(s: Ssa&, i: i64) {
    var free: i64[32] = [SSA_FAR; 32];
    let start = s.ra_intervals[i].start;
    let end = s.ra_intervals[i].end;
    ssa_blocked(s, i, s.ra_clobbers[..], s.ra_masks[..], s.vol, free);
    if s.ra_strong.len > 0 { ssa_blocked(s, i, s.ra_strong[..], s.ra_strong_masks[..], s.pres, free); }
    var lost: i64[32] = free;
    for r in 0..16 { if s.ra_active[r] >= 0 { free[r] = 0; } }
    for x in s.ra_inactive { let r = s.ra_intervals[x].reg; if r < 16 { free[r] = min(free[r], ssa_meet(s, i, x)); } }
    var in_bare = s.ra_part > 0 && start < s.blocks[s.ra_layout[s.ra_part]].from;
    var ffreq = s.ra_frame_freq;
    if in_bare {
        var db = ssa_block_at(s, start);
        while true {
            if s.marks[db] != 0 {
                in_bare = false;
                ffreq = max(ffreq, s.blocks[db].freq);
                break;
            }
            if db == 0 { break; }
            db = s.blocks[db].idom;
        }
    }
    let keep_bare = in_bare && ffreq < s.blocks[0].freq * 0.85;
    var pick = ssa_hint(s, i, free);
    if pick >= 16 { pick = -1; }
    if pick >= 0 && s.pres >> (pick as u32) & 1 != 0 && (keep_bare || s.ra_used >> (pick as u32) & 1 == 0) { pick = -1; }
    if pick < 0 { for r in SSA_PICK { if s.vol >> (r as u32) & 1 != 0 && free[r] >= end { pick = r as i64; break; } } }
    if pick < 0 && !keep_bare { for r in SSA_PICK { if s.pres >> (r as u32) & 1 != 0 && s.ra_used >> (r as u32) & 1 != 0 && free[r] >= end { pick = r as i64; break; } } }
    if pick >= 0 { ssa_assign(s, i, pick, SSA_FAR); return; }
    var most: i64 = -1;
    let most_mask = if keep_bare { s.vol } else { s.vol | s.ra_used };
    for r in SSA_PICK { if most_mask >> (r as u32) & 1 != 0 && (most < 0 || free[r] > free[most]) { most = r as i64; } }
    // A register that is not in use yet has to be saved and restored.
    var fresh: i64 = -1;
    var fresh_part: i64 = -1;
    for r in SSA_PICK {
        if s.pres >> (r as u32) & 1 != 0 && s.ra_used >> (r as u32) & 1 == 0 {
            if free[r] >= end { fresh = r as i64; break; }
            if fresh_part < 0 || free[r] > free[fresh_part] { fresh_part = r as i64; }
        }
    }
    let in_loop = ssa_in_loop(s, i);
    let need = ssa_next_point(s, i, start, USE_REG);
    // Preserve bare prefix when all volatile GPRs are busy by moving a slow-path-only (nx >= cut) volatile GPR into a free XMM register.
    if keep_bare && (most < 0 || ssa_legal(s, free[most]) <= start) {
        let cut = s.blocks[s.ra_layout[s.ra_part]].from;
        var need_now_b = need <= start + 1;
        if !need_now_b && need != SSA_FAR {
            need_now_b = true;
            var k = start >> 2;
            let k_end = need >> 2;
            while k < k_end {
                if s.ra_code[k].op != 0 { need_now_b = false; break; }
                k += 1;
            }
        }
        let start_b = ssa_block_at(s, start);
        let legal = ssa_legal(s, start);
        if (need_now_b || need < cut) && (s.blocks[start_b].depth == 0 || legal == s.blocks[start_b].from) {
            let from = if start & 3 == 1 { start } else { start & ~3 };
            let any_i = ssa_next_point(s, i, start + 1, USE_ANY);
            var best_r: i64 = -1;
            var best_xr: i64 = -1;
            var best_free: i64 = 0;
            for r_u8 in SSA_PICK {
                let r = r_u8 as i64;
                if (s.vol >> (r as u32) & 1) == 0 { continue; }
                let x = s.ra_active[r];
                if x < 0 || (s.ra_intervals[x].start as i64) >= legal { continue; }
                let xv = s.ra_intervals[x].value;
                if s.values[xv].ty != ST_INT || s.values[xv].op == SO_MOVI { continue; }
                if ssa_next_point(s, x, from, USE_ANY) < cut { continue; }
                var rf = lost[r];
                for y in s.ra_inactive {
                    if s.ra_intervals[y].reg == r { rf = min(rf, ssa_meet(s, i, y)); }
                }
                if ssa_legal(s, rf) <= start || (any_i >= rf && need > start + 1) { continue; }
                if best_r >= 0 && rf <= best_free { continue; }
                let xr = ssa_bare_xmm_free(s, x, legal, min(s.ra_intervals[x].end as i64, cut), -1);
                if xr < 0 { continue; }
                best_r = r;
                best_xr = xr;
                best_free = rf;
            }
            if best_r >= 0 {
                let x = s.ra_active[best_r];
                s.ra_active[best_r] = -1;
                let tail = ssa_split(s, x, legal);
                if (s.ra_intervals[tail].start as i64) >= cut {
                    ssa_push(s, tail);
                } else {
                    if (s.ra_intervals[tail].end as i64) > cut { ssa_push(s, ssa_split(s, tail, cut)); }
                    ssa_assign(s, tail, best_xr, SSA_FAR);
                }
                ssa_assign(s, i, best_r, best_free);
                return;
            }
        }
    }
    let thresh = if in_bare { if ffreq < s.blocks[0].freq * 0.65 { 12.0 * s.blocks[0].freq } else { 4.0 * s.blocks[0].freq } } else if in_loop { 0.25 * ffreq } else if s.ra_used != 0 { 1.0 * ffreq } else { 2.0 * ffreq };
    if fresh >= 0 {
        if ssa_weight(s, i) + (if s.ra_first[s.ra_intervals[i].value] == i { 0.0 } else { 0.5 }) > thresh { ssa_assign(s, i, fresh, SSA_FAR); return; }
    } else if fresh_part >= 0 && ssa_legal(s, free[fresh_part]) > start && (most < 0 || free[fresh_part] > free[most]) {
        let any_fp = ssa_next_point(s, i, start + 1, USE_ANY);
        if any_fp < free[fresh_part] && ssa_weight(s, i) + (if s.ra_first[s.ra_intervals[i].value] == i { 0.0 } else { 0.5 }) > thresh {
            ssa_assign(s, i, fresh_part, free[fresh_part]);
            return;
        }
    }
    if most >= 0 && ssa_legal(s, free[most]) > start {
        // Worth it only if something happens before the register is lost.
        let any = ssa_next_point(s, i, start + 1, USE_ANY);
        if any < free[most] || need <= start + 1 { ssa_assign(s, i, most, free[most]); return; }
    }
    if fresh >= 0 {
        var need_now = need <= start + 1;
        if !need_now && need != SSA_FAR {
            need_now = true;
            var k = start >> 2;
            let k_end = need >> 2;
            while k < k_end {
                if s.ra_code[k].op != 0 { need_now = false; break; }
                k += 1;
            }
        }
        if !need_now { ssa_spill(s, i); return; }
        ssa_assign(s, i, fresh, SSA_FAR);
        return;
    }
    ssa_take(s, i, lost, 0);
}

fn ssa_try_xmm(s: Ssa&, i: i64) {
    var free: i64[32] = [SSA_FAR; 32];
    let end = s.ra_intervals[i].end;
    ssa_blocked_xmm(s, i, free);
    var lost: i64[32] = free;
    for r in 0..SSA_XMM_COUNT { if s.ra_active[LOC_XMM + r] >= 0 { free[LOC_XMM + r] = 0; } }
    for x in s.ra_inactive { let r = s.ra_intervals[x].reg; if r >= LOC_XMM { free[r] = min(free[r], ssa_meet(s, i, x)); } }
    var pick = ssa_hint(s, i, free);
    if pick >= 0 && pick < LOC_XMM { pick = -1; }
    if pick < 0 {
        pick = LOC_XMM;
        for r in 0..SSA_XMM_COUNT { if free[LOC_XMM + r] > free[pick] { pick = LOC_XMM + r; } }
    }
    let start = s.ra_intervals[i].start;
    if free[pick] >= end || ssa_legal(s, free[pick]) > start && (ssa_next_point(s, i, start + 1, USE_ANY) < free[pick] || ssa_next_point(s, i, start, USE_REG) <= start + 1) {
        ssa_assign(s, i, pick, free[pick]);
        return;
    }
    ssa_take(s, i, lost, LOC_XMM);
}

const CHEAP_NEAR: i64 = 4;
const CHEAP_TIMES: i64 = 1000000;

// Whether an interval can stay in its slot in the loop at h without more than a few reads of it.
fn ssa_cheap(s: const Ssa&, i: i64, h: i64, pos: i64) -> bool {
    let from = s.blocks[h].from;
    let v = s.ra_intervals[i].value;
    if s.ra_intervals[s.ra_first[v]].start >= from { return false; }
    if s.ra_intervals[i].start < from && pos > from && ssa_leave_loops(s, i, pos) > from { return false; }
    let g = s.ra_global[v];
    if g >= 0 && ssa_bit(s.ra_live_in[h * s.ra_words..], g) {
        return ssa_used_in_loop(s, i, h) < 2;
    }
    var p = s.ra_intervals[i].point;
    while p >= 0 && s.ra_points[p].pos < pos { p = s.ra_points[p].next; }
    return p < 0 || s.ra_points[p].kind == USE_ANY || !ssa_inside(s, ssa_block_at(s, s.ra_points[p].pos), h);
}

// Takes the register whose value is needed last, or leaves the interval in its slot.
fn ssa_take(s: Ssa&, i: i64, lost: const i64[32]&, base: i64) {
    let start = s.ra_intervals[i].start;
    let from = if start & 3 == 1 { start } else { start & ~3 };
    let h = s.blocks[ssa_block_at(s, start)].header;
    var next: i64[32] = [0; 32];
    var in_h: bool[32] = [false; 32];
    var cold_next: bool[32] = [false; 32];
    for r in base..base + 16 {
        let allowed = if base == 0 { (s.vol | s.pres) >> (r as u32) & 1 != 0 } else { r < base + SSA_XMM_COUNT };
        if allowed { next[r] = SSA_FAR; }
        let x = s.ra_active[r];
        if x >= 0 {
            next[r] = ssa_next_point(s, x, from, USE_ANY);
            // An interval that starts here as well can only give its register up as a whole.
            if next[r] <= (if s.ra_intervals[x].start >= ssa_legal(s, start) { start | 3 } else { start }) { next[r] = 0; }
            else if h >= 0 {
                if next[r] < SSA_FAR && ssa_inside(s, ssa_block_at(s, next[r]), h) { in_h[r] = true; }
                else {
                    let g = s.ra_global[s.ra_intervals[x].value];
                    if g >= 0 && ssa_bit(s.ra_live_in[h * s.ra_words..], g) && ssa_used_in_loop(s, x, h) > 0 { in_h[r] = true; }
                }
            }
        }
    }
    for x in s.ra_inactive {
        let r = s.ra_intervals[x].reg;
        if next[r] == 0 || ssa_meet(s, i, x) == SSA_FAR { continue; }
        next[r] = min(next[r], ssa_next_point(s, x, from, USE_ANY));
    }
    for r in base..base + 16 {
        if next[r] > 0 && next[r] < SSA_FAR && ssa_rare(s, ssa_block_at(s, next[r])) { cold_next[r] = true; }
    }
    var best: i64 = -1;
    for r in base..base + 16 {
        if next[r] <= 0 || ssa_legal(s, lost[r]) <= start { continue; }
        if best < 0 { best = r; continue; }
        if h >= 0 && in_h[r] != in_h[best] {
            // Prefer evicting a value not used inside loop h over one used on every iteration of h.
            if !in_h[r] && min(next[r], lost[r]) > start + CHEAP_NEAR { best = r; }
            continue;
        }
        let cr = cold_next[r] && min(next[r], lost[r]) > start + CHEAP_NEAR;
        let cb = cold_next[best] && min(next[best], lost[best]) > start + CHEAP_NEAR;
        if cr != cb {
            if cr { best = r; }
            continue;
        }
        if min(next[r], lost[r]) > min(next[best], lost[best]) { best = r; }
    }
    let need = ssa_next_point(s, i, start, USE_REG);
    var any = ssa_next_point(s, i, start, USE_ANY);
    if h >= 0 {
        // Better a value that the loop only reads: it is in its slot already, and instructions can read it there.
        var cheap: i64 = -1;
        for r in base..base + 16 {
            if s.ra_active[r] < 0 || next[r] <= start + CHEAP_NEAR || lost[r] < next[r] && lost[r] < SSA_FAR { continue; }
            if (cheap < 0 || (!in_h[r] && in_h[cheap]) || (in_h[r] == in_h[cheap] && next[r] > next[cheap])) && ssa_cheap(s, s.ra_active[r], h, start) { cheap = r; }
        }
        if cheap >= 0 && cheap != best && !ssa_cheap(s, i, h, start) {
            if best < 0 || (!in_h[cheap] && in_h[best]) || (next[cheap] - start) * CHEAP_TIMES >= min(next[best], lost[best]) - start { best = cheap; any = start; }
        }
    }
    if best < 0 || need > start + 1 && any >= min(next[best], lost[best]) {
        if need <= start { s.failed = true; return; }
        ssa_spill(s, i);
        return;
    }
    if h >= 0 && in_h[best] && need > start + 1 && s.ra_active[best] >= 0 &&
        s.blocks[ssa_block_at(s, start)].freq < s.blocks[h].freq * 0.5 &&
        ssa_weight(s, i) < ssa_weight(s, s.ra_active[best]) {
        ssa_spill(s, i);
        return;
    }
    if h < 0 && need > start + 1 && s.ra_active[best] >= 0 && !cold_next[best] &&
        s.blocks[ssa_block_at(s, start)].freq < s.blocks[0].freq * 0.25 &&
        ssa_weight(s, i) * 2.0 < ssa_weight(s, s.ra_active[best]) {
        ssa_spill(s, i);
        return;
    }
    let x = s.ra_active[best];
    if x >= 0 {
        let legal = ssa_legal(s, start);
        s.ra_active[best] = -1;
        if s.ra_intervals[x].start >= legal { ssa_spill(s, x, 0, best); }
        else { ssa_spill(s, ssa_split(s, x, ssa_leave_at(s, x, legal)), start, best); }
    }
    var k: i64 = 0;
    while k < s.ra_inactive.len {
        let y = s.ra_inactive[k];
        if s.ra_intervals[y].reg == best && ssa_meet(s, i, y) != SSA_FAR {
            // It is in a hole, so the rest starts later.
            ssa_push(s, ssa_split(s, y, start));
            s.ra_inactive[k] = s.ra_inactive[s.ra_inactive.len - 1];
            s.ra_inactive.pop();
        } else { k += 1; }
    }
    ssa_assign(s, i, best, lost[best]);
}

// ---- Places and moves ----

fn ssa_loc(s: const Ssa&, v: i64, pos: i64) -> i64 {
    if s.values[v].op == SO_CONST { return -10 - v; }
    var i = s.ra_first[v];
    while i >= 0 {
        let x = s.ra_intervals[i];
        if pos < x.end || x.next < 0 || s.ra_intervals[x.next].start > pos {
            if x.reg >= 0 { return x.reg; }
            return if s.values[v].op == SO_MOVI { -10 - s.values[v].a } else { LOC_SLOT + v };
        }
        i = x.next;
    }
    return LOC_SLOT + v;
}

fn ssa_note_move(s: Ssa&, edge: bool, pos: i64, from: i64, to: i64, value: i64, result: i64, freq: f64) {
    if from == to || to <= -10 { return; }
    let x = SsaMove { pos: pos, from: from, to: to, value: value, result: result, freq: freq };
    if edge { s.ra_edges.push(x); } else { s.ra_moves.push(x); }
    if from >= LOC_SLOT && from < LOC_OUT { s.ra_slotted[from - LOC_SLOT] = true; }
    if to >= LOC_SLOT && to < LOC_OUT {
        s.ra_slotted[to - LOC_SLOT] = true;
        if value == result { s.ra_out_cost[value] += freq; }
    }
}

// Collects the moves between the parts of values and along edges, and decides
// where values are stored to their slots.
fn ssa_resolve(s: Ssa&) {
    s.ra_moves.clear();
    s.ra_edges.clear();
    s.ra_stored.clear(); s.ra_stored.resize(s.values.len, false);
    s.ra_slotted.clear(); s.ra_slotted.resize(s.values.len, false);
    s.ra_out_cost.clear(); s.ra_out_cost.resize(s.values.len, 0.0);
    // The values that have a new part from the start of each block.
    s.ra_cut.clear();
    s.ra_cut.resize(s.blocks.len * s.ra_words, 0);
    for i in 0..s.ra_intervals.len {
        let x = s.ra_intervals[i];
        if x.reg < 0 && s.values[x.value].op != SO_MOVI { s.ra_slotted[x.value] = true; }
        if x.next < 0 { continue; }
        let y = s.ra_intervals[x.next];
        if x.end != y.start || x.reg == y.reg { continue; }
        let b = ssa_block_at(s, y.start);
        if s.blocks[b].from == y.start {
            let g = s.ra_global[x.value];
            if g >= 0 { s.ra_cut[b * s.ra_words + (g >> 6)] |= (1 as u64) << ((g & 63) as u32); }
            continue;
        }
        // Such a move would overwrite an operand. Leave the function to the other generator.
        if y.reg >= 0 && ssa_read_from(s, y.start, y.reg) { s.failed = true; return; }
        ssa_note_move(s, false, y.start, ssa_loc(s, x.value, x.end - 1), ssa_loc(s, x.value, y.start), x.value, x.value, s.blocks[b].freq);
    }
    // Identify single-instruction SO_RET blocks whose incoming edges can move directly into SO_RET's fixed registers.
    for t in s.ra_layout {
        s.blocks[t].pure_ret = false;
        let blk = s.blocks[t];
        if t == 0 || blk.phis >= 0 || blk.to != blk.from + 4 { continue; }
        let c = s.ra_code[blk.from / 4];
        if c.op != SO_RET || c.uses_len == 0 { continue; }
        var ok = true;
        for u in c.uses..c.uses + c.uses_len {
            let x = s.ra_uses[u];
            if x.fixed < 0 { ok = false; break; }
            for u2 in c.uses..u {
                if s.ra_uses[u2].value == x.value { ok = false; break; }
            }
            if !ok { break; }
        }
        if !ok { continue; }
        for m in s.ra_moves {
            if m.pos >= blk.from && m.pos < blk.to { ok = false; break; }
        }
        if !ok { continue; }
        if blk.only < 0 {
            var reach_preds: i64 = 0;
            for k in 0..blk.preds {
                let p = s.pred_pool[blk.pred + k];
                if !ssa_reaches(s, p, t) { continue; }
                reach_preds += 1;
                if reach_preds > 2 || ssa_succ_count(s, p) != 1 { ok = false; break; }
            }
        }
        if ok { s.blocks[t].pure_ret = true; }
    }
    // Values of one part are at the same place at both ends of an edge.
    s.ra_parted.clear();
    s.ra_parted.resize(s.ra_words, 0);
    for v, g in s.ra_globals {
        let i = s.ra_first[v];
        if i < 0 || s.ra_intervals[i].next >= 0 { s.ra_parted[g >> 6] |= (1 as u64) << ((g & 63) as u32); }
    }
    for t, at in s.ra_layout {
        for k in 0..s.blocks[t].preds {
            let p = s.pred_pool[s.blocks[t].pred + k];
            if !ssa_reaches(s, p, t) { continue; }
            let above = at > 0 && s.ra_layout[at - 1] == p;
            // The end of a block with one successor, or else the start of the successor.
            let single = ssa_succ_count(s, p) == 1;
            let place = if single { p * 2 + 1 } else { t * 2 };
            let freq = s.blocks[if single { p } else { t }].freq;
            if s.blocks[t].pure_ret {
                let c = s.ra_code[s.blocks[t].from / 4];
                for u in c.uses..c.uses + c.uses_len {
                    let x = s.ra_uses[u];
                    ssa_note_move(s, true, place, ssa_loc(s, x.value, s.blocks[p].to - 1), x.fixed, x.value, x.value, freq);
                }
                continue;
            }
            for w in 0..s.ra_words {
                var bits = s.ra_live_in[t * s.ra_words + w] & s.ra_parted[w];
                if above { bits &= s.ra_cut[t * s.ra_words + w]; }
                while bits != 0 {
                    let v = s.ra_globals[w * 64 + ssa_lowest(bits)];
                    bits = bits & (bits - 1);
                    ssa_note_move(s, true, place, ssa_loc(s, v, s.blocks[p].to - 1), ssa_loc(s, v, s.blocks[t].from), v, v, freq);
                }
            }
            var phi = s.blocks[t].phis;
            while phi >= 0 {
                let x = s.values[phi];
                if x.live && x.same < 0 {
                    let a = s.args[x.a + k];
                    if a >= 0 { ssa_note_move(s, true, place, ssa_loc(s, a, s.blocks[p].to - 1), ssa_loc(s, phi, s.blocks[t].from), a, phi, freq); }
                }
                phi = x.next;
            }
        }
    }
    let bare_cut: i64 = if s.ra_part > 0 { s.blocks[s.ra_layout[s.ra_part]].from } else { -1 };
    let bare_bonus: f64 = if s.ra_part > 0 { 6.0 * (s.blocks[0].freq - s.ra_frame_freq) } else { 0.0 };
    for v in 0..s.values.len {
        let i = s.ra_first[v];
        if i < 0 || !s.ra_slotted[v] || s.values[v].op == SO_MOVI { continue; }
        // A parameter arriving on the stack already lives in its immutable caller slot.
        if ssa_on_stack(s, v) { s.ra_stored[v] = true; continue; }
        let def_freq = s.blocks[s.values[v].bb].freq;
        if bare_cut > 0 && s.blocks[s.values[v].bb].from < bare_cut && (s.ra_frame_freq < s.blocks[0].freq * 0.95 || s.ra_out_cost[v] < def_freq + bare_bonus) { continue; }
        if s.ra_intervals[i].reg >= 0 && s.ra_out_cost[v] >= def_freq { s.ra_stored[v] = true; }
    }
}

struct SsaRoom { lo: i64 = 0, hi: i64 = 0 }

// The parts of the function in which a value lives, in order.
fn ssa_rooms(s: const Ssa&, v: i64, out: SsaRoom[>..]&) {
    let first = out.len;
    var i = s.ra_first[v];
    while i >= 0 {
        var span = s.ra_intervals[i].span;
        while span >= 0 {
            let x = s.ra_spans[span];
            let lo = x.lo & ~3;
            if out.len > first && out[out.len - 1].hi >= lo { out[out.len - 1].hi = max(out[out.len - 1].hi, x.hi); }
            else { out.push(SsaRoom { lo: lo, hi: x.hi }); }
            span = x.next;
        }
        i = s.ra_intervals[i].next;
    }
}

const SSA_JOIN: i64 = 4000000; // the most parts of lives that ssa_join looks at in a function

// Lets values that move from slot to slot along edges share one if they never live at once, the most frequent moves
// first. Each value gets the first one of its group in s.marks.
fn ssa_join(s: Ssa&) {
    s.marks.clear();
    for v in 0..s.values.len { s.marks.push(v); }
    var moves: SsaMove[>..] = [];
    for x in s.ra_edges {
        if x.value == x.result || x.from != LOC_SLOT + x.value || x.to != LOC_SLOT + x.result { continue; }
        if s.values[x.value].ty == ST_V128 || s.values[x.result].ty == ST_V128 { continue; }
        if ssa_on_stack(s, x.value) { continue; }
        moves.push(x);
    }
    if moves.len == 0 { return; }
    sort(moves) { x, y => x.freq > y.freq || x.freq == y.freq && (x.result < y.result || x.result == y.result && x.value < y.value) }
    // The rooms of the group of its first value are in pool[at[v]..to[v]].
    var pool: SsaRoom[>..] = [];
    var at: i64[>..] = [];
    var to: i64[>..] = [];
    at.resize(s.values.len, -1);
    to.resize(s.values.len, 0);
    for x in moves {
        var pair: i64[2] = [x.value, x.result];
        for k in 0..2 {
            let v = pair[k];
            if at[v] < 0 {
                at[v] = pool.len;
                ssa_rooms(s, v, pool);
                to[v] = pool.len;
            }
            while s.marks[pair[k]] != pair[k] { pair[k] = s.marks[pair[k]]; }
        }
        let a = pair[0];
        let b = pair[1];
        if a == b { continue; }
        if pool.len > SSA_JOIN { return; }
        let first = pool.len;
        var i = at[a];
        var j = at[b];
        var end: i64 = 0;
        var fits = true;
        while i < to[a] || j < to[b] {
            let left = j == to[b] || i < to[a] && pool[i].lo < pool[j].lo;
            let r = if left { pool[i] } else { pool[j] };
            if left { i += 1; } else { j += 1; }
            if r.lo < end { fits = false; break; }
            end = r.hi;
            pool.push(r);
        }
        if !fits { pool.resize(first, SsaRoom {}); continue; }
        at[a] = first;
        to[a] = pool.len;
        s.marks[b] = a;
    }
}

// Gives slots to values so that values that never live at once can share.
fn ssa_slots(s: Ssa&, pushes: i64, params: i64) {
    s.ra_home.clear();
    s.ra_home.resize(s.values.len, -1);
    ssa_join(s);
    // The whole life of each group.
    var froms: i64[>..] = [];
    var tos: i64[>..] = [];
    froms.resize(s.values.len, SSA_FAR);
    tos.resize(s.values.len, 0);
    for v in 0..s.values.len {
        if !s.ra_slotted[v] || s.values[v].op == SO_CONST || s.ra_first[v] < 0 { continue; }
        if ssa_on_stack(s, v) { continue; }
        var g = v;
        while s.marks[g] != g { g = s.marks[g]; }
        s.marks[v] = g;
        var i = s.ra_first[v];
        froms[g] = min(froms[g], s.ra_intervals[i].start);
        while s.ra_intervals[i].next >= 0 { i = s.ra_intervals[i].next; }
        tos[g] = max(tos[g], s.ra_intervals[i].end);
    }
    // By start of life.
    var starts: i64[>..] = [];
    for v in 0..s.values.len { if froms[v] != SSA_FAR { starts.push(froms[v] * 1048576 + v); } }
    starts.sort();
    var ends: i64[>..] = [];
    var offsets: i64[>..] = [];
    var top = s.ra_out_bytes;
    for x in starts {
        let v = x & 1048575;
        let start = x >> 20;
        var found: i64 = -1;
        if s.values[v].ty != ST_V128 { for k in 0..ends.len { if ends[k] <= start & ~3 { found = k; break; } } }
        if found < 0 { found = ends.len; ends.push(0); offsets.push(top); top += if s.values[v].ty == ST_V128 { 16 } else { 8 }; }
        ends[found] = if s.values[v].ty == ST_V128 { SSA_FAR } else { tos[v] };
        s.ra_home[v] = offsets[found];
    }
    for v in 0..s.values.len { if s.ra_home[v] < 0 && s.marks[v] != v { s.ra_home[v] = s.ra_home[s.marks[v]]; } }
    s.ra_frame = top;
    s.ra_bare_delta = top + pushes * 8;
    s.ra_back = top + pushes * 8 + 8 + s.extra * 8;
    for p in 0..params {
        if s.places[p] >= 0 { continue; }
        s.ra_home[s.list[p]] = top + pushes * 8 + 8 + (s.extra + s.places[p]) * 8;
    }
}
