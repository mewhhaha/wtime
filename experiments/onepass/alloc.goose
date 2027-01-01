// Gives every value one place for its whole life: a register or a stack slot.
// A walk backwards finds lifetimes, unused values and the operands that go into
// the instruction of their user. A walk forwards hands out the registers.
import std;
import asm;
import wasm;
import ir;

const NOWHERE: i32 = -1;
const FOLDED: i32 = -2; // computed by the instruction that uses it
const AGAIN: i32 = -3;  // another value plus a constant, computed at each use
const SLOT: i64 = 64;
const BROAD: i64 = 0x80000; // slots of 16 bytes
const INCOMING: i64 = 0x100000;
const OUTGOING: i64 = 0x200000;

const N_ARGS: i64 = 7;
let ARG_REGS: u8[7] = [7, 6, 2, 8, 9, 10, 11];
let INT_ORDER: u8[12] = [7, 6, 2, 8, 9, 10, 11, 3, 5, 12, 13, 14];
const CALLEE_SAVED: i64 = 0x7028; // rbx rbp r12 r13 r14

struct Reload { at: u32, reg: u32, value: u32 }
// A value that lives in a slot, for a part of a block also in a register.
struct Copy { at: u32, until: u32, reg: u32, value: u32, load: bool }
// Values that instructions read, from the last instruction to the first.
struct Touch2 { at: u32, value: u32, next: u32 }

var seq: u32[>..] = []; // values in the order of the code
var block_seq: u32[>..] = []; var block_len: u32[>..] = [];
// Blocks that only run after the one before. In between can be blocks that trap.
var chain: u32[>..] = []; var chain_end: u32[>..] = []; // the first block, and the end of the last
var block_pos: u32[>..] = []; var block_end: u32[>..] = [];
var call_sum: u32[>..] = []; var div_sum: u32[>..] = [];
var start: u32[>..] = []; var last: u32[>..] = []; var weight: f32[>..] = [];
var home: i32[>..] = []; var hint: i32[>..] = [];
var writes_before: u32[>..] = [];
var saved: u32[>..] = []; // the slot of a value, if it has one, plus 1
var until: u32[>..] = []; // where a value leaves its register for its slot, or is AGAIN from there if it has none
var near: u32[>..] = []; // its next use, if that is in the same block
var touched: Touch2[>..] = [];
var copies: Copy[>..] = [];
var copy_of: u32[>..] = [];
var slots: u32[>..] = []; var broad: u32[>..] = []; // until where each is taken
var reloads: Reload[>..] = [];
// What each register holds, until where, and which copy it is.
var holder: u32[32] = [0; 32]; var busy: u32[32] = [0; 32]; var open: u32[32] = [0; 32];
var read_at: u32[32] = [0; 32];
var used_regs: i64 = 0;
var held: i64 = 0; // registers that hold something, or did before the last call
var out_words: i64 = 0;

inline fn is_effect(op: i64) -> bool { return (op >= GSET && op <= CALLI && op != MEMSIZE) || op == FILL || op == COPY || op == INIT || op == WIDE || op == TGET || op == TSET || (op >= LOAD16 && op <= STORE16) || is_div(op) || (op >= 0xa8 && op <= 0xb1 && op != 0xac && op != 0xad); }
inline fn is_div(op: i64) -> bool { return (op >= 0x6d && op <= 0x70) || (op >= 0x7f && op <= 0x82); }

const WIDES: i64 = 1 << 20; // counts in div_sum of what changes the float registers instead of RDX
fn loop_weight(l: i64) -> i64 { return 1 << (3 * min(loops[l].depth as i64, 6)); }

// Registers don't matter behind a call that is the last thing before a trap.
// The same for the last call of a function.
fn goes_on(v: i64) -> bool { return ins[v].next != 0 || (blocks[ins[v].bb].term < TRAP && ins[v].bits != TAIL); }
fn number() {
    seq.clear(); block_seq.clear(); block_len.clear(); block_pos.clear(); block_end.clear(); chain.clear(); chain_end.clear(); call_sum.clear(); div_sum.clear();
    start.clear(); start.resize(ins.len, 0); writes_before.clear(); writes_before.resize(ins.len, 0);
    var first: i64 = 0; var tip: i64 = 0;
    var pos: i64 = 0; var calls: i64 = 0; var divs: i64 = 0; var writes: i64 = 0;
    for i in blocks.len { let b .= blocks[i];
        block_pos.push(pos as! u32); block_seq.push(seq.len as! u32);
        call_sum.push(calls as! u32); div_sum.push(divs as! u32);
        pos += 1;
        var phi: i64 = b.phis;
        while phi != 0 { start[phi] = (pos - 1) as! u32; phi = ins[phi].next; }
        let w = loop_weight(b.loop_id);
        var v: i64 = b.first;
        while v != 0 {
            let x .= ins[v];
            let op: i64 = x.op;
            start[v] = pos as! u32;
            writes_before[v] = writes as! u32;
            if op == CALL || op == CALLI {
                writes += 1;
                if goes_on(v) { calls = min(calls + w, 0x7fffffff); }
            }
            else if (op >= 0x36 && op <= STORE16) || op == FILL || op == COPY || op == INIT { writes += 1; }
            else if op == WIDE { writes += 1; divs += WIDES; }
            else if is_div(op) { divs += 1; }
            seq.push(v as! u32);
            call_sum.push(calls as! u32); div_sum.push(divs as! u32);
            pos += 1;
            v = x.next;
        }
        block_len.push((seq.len - block_seq[i]) as! u32);
        block_end.push(pos as! u32);
        call_sum.push(calls as! u32); div_sum.push(divs as! u32);
        pos += 1;
        let before: i64 = b.idom;
        let traps = b.term >= TRAP;
        if i == 0 || b.preds != 1 || !(before == tip || (traps && before >= first)) || i - first > 24 { first = i; tip = i; }
        else if !traps { tip = i; }
        chain.push(first as! u32); chain_end.push(0);
        // Nothing runs behind a block without code.
        if gone(i) { first = i + 1; tip = -1; }
    }
    var end: i64 = 0; var i = blocks.len;
    while i > 0 { i -= 1; if end == 0 { end = block_end[i]; } chain_end[i] = end as! u32; if chain[i] == i { end = 0; } }
}

var use_pos: i64 = 0; var use_loop: i64 = 0; var use_weight: f32 = 1.0; var use_block: i64 = 0; var use_writes: i64 = 0;
var exact: bool = false; var placed: u8[>..] = []; // values with a user that needs them in a place
fn use_here(v: i64) {
    let x .= ins[v];
    if x.op == CONST || v == 0 { return; }
    if exact { placed[v] = 1; }
    var end = use_pos;
    var l = use_loop;
    let b = x.bb;
    while l != 0 && b < loops[l].header { end = block_end[loops[l].last]; l = loops[l].parent; }
    if end > last[v] { last[v] = end as! u32; }
    weight[v] += use_weight;
    let next: i64 = near[v];
    if next != use_pos && blocks[use_block].term < TRAP {
        touched.push(Touch2 { at: use_pos as! u32, value: v as! u32, next: next as! u32 });
        near[v] = use_pos as! u32;
    }
}
// A load whose only user can read memory itself.
var may_fold = true;
fn fold_load(v: i64, op: i64) -> bool {
    let x .= ins[v];
    if !may_fold || x.op != op || uses[v] != 1 || x.bb != use_block || writes_before[v] != use_writes { return false; }
    home[v] = FOLDED;
    use_here(x.a); use_here(x.c);
    return true;
}
fn use_or_fold(v: i64, op: i64) { if !fold_load(v, op) { use_here(v); } }
fn is_compare(op: i64) -> bool { return op >= 0x45 && op <= 0x66; }
fn use_compare(c: i64) {
    let op: i64 = ins[c].op; let a: i64 = ins[c].a; let b: i64 = ins[c].b;
    if op >= 0x5b { use_here(a); use_here(b); return; }
    let load: i64 = if op >= 0x50 { 0x29 } else { 0x28 };
    if fold_load(b, load) { use_here(a); return; }
    if (b == 0 || (is_const(b) && ins[b].imm == 0)) {
        // x & y against 0 is one instruction.
        let k = op - (if op >= 0x50 { 0x50 } else { 0x45 });
        let x .= ins[a];
        if k <= 2 && is_and(x.op) && uses[a] == 1 && x.bb == use_block { home[a] = FOLDED; use_here(x.a); use_here(x.b); return; }
    }
    if b == 0 || is_const(b) {
        // Bytes compare with small constants in memory.
        if (b == 0 || (ins[b].imm >= 0 && ins[b].imm < 128)) && (fold_load(a, 0x2d) || fold_load(a, 0x31)) { return; }
        if (b == 0 || fits32(ins[b].imm)) && fold_load(a, load) { return; }
    }
    use_here(a); use_here(b);
}
// Two bytes that change places.
fn turns(v: i64, by: i64) -> bool { let x .= ins[v]; return x.op == BSWAP && x.ty == I32 && ins[x.a].bits <= 16 && uses[v] == 1 && x.bb == use_block && is_const(by) && ins[by].imm == 16; }
fn is_and(op: i64) -> bool { return op == 0x71 || op == 0x83; }
// The conditions of a branch that takes one jump for each of its two parts.
fn splits(c: i64) -> bool {
    let x .= ins[c];
    return (x.op == 0x71 || x.op == 0x72) && ins[x.a].bits <= 1 && ins[x.b].bits <= 1 && (is_compare(ins[x.a].op) || is_compare(ins[x.b].op));
}
fn joins(c: i64) -> bool { return uses[c] == 1 && (ins[c].bb == use_block || !(ins[c].bb < loops[use_loop].header)); }
recursive fn use_branch(c: i64) {
    if !splits(c) || !joins(c) { use_cond(c); return; }
    home[c] = FOLDED;
    use_branch(ins[c].a);
    // Loads always run, so they can't be behind the first jump.
    let was = may_fold; may_fold = false;
    use_branch(ins[c].b);
    may_fold = was;
}
fn use_cond(c: i64) {
    if ins[c].op == THREW { home[c] = FOLDED; return; }
    if is_and(ins[c].op) && joins(c) && !splits(c) { home[c] = FOLDED; use_here(ins[c].a); use_here(ins[c].b); return; }
    if is_compare(ins[c].op) && joins(c) {
        home[c] = FOLDED;
        // The operands are read here, so loads can only join from this block.
        use_compare(c);
    } else { use_here(c); }
}
fn use_edge(e: i64) {
    let to: i64 = edges[e].to;
    var phi: i64 = blocks[to].phis;
    while phi != 0 {
        if uses[phi] > 0 {
            let x: i64 = phi_ops[ins[phi].imm + edges[e].idx];
            use_here(x);
            weight[phi] += use_weight;
            if hint[x] == NOWHERE { hint[x] = phi as! i32; }
            if hint[phi] == NOWHERE { hint[phi] = x as! i32; }
        }
        phi = ins[phi].next;
    }
}
fn flat_loc(index: i64, float: bool, stack: i64&, ints: i64&, floats: i64&, area: i64) -> i64 {
    if float { if floats < 8 { floats += 1; return 15 + floats; } }
    else if ints < N_ARGS { ints += 1; return ARG_REGS[ints - 1]; }
    stack += 1;
    return area + stack - 1;
}
fn want(v: i64, loc: i64) { if loc < 32 && ins[v].op != PHI { hint[v] = (-2 - loc) as! i32; } }

var param_loc: u32[>..] = [];
fn lifetimes() {
    let n = ins.len;
    param_loc.clear();
    var ps: i64 = 0; var pi: i64 = 0; var pf: i64 = 0;
    for i in block_len[0] {
        let v = seq[i];
        if ins[v].op != PARAM { break; }
        param_loc.push(flat_loc(i, is_float(v), ps, pi, pf, INCOMING) as! u32);
    }
    last.clear(); last.resize(n, 0); weight.clear(); weight.resize(n, 0.0);
    home.clear(); home.resize(n, NOWHERE); hint.clear(); hint.resize(n, NOWHERE);
    near.clear(); near.resize(n, 0x7fffffff); touched.clear();
    placed.clear(); placed.resize(n, 0);
    out_words = 0;
    var bi = blocks.len;
    while bi > 0 {
        bi -= 1;
        let b .= blocks[bi];
        use_block = bi; use_loop = b.loop_id; use_weight = if b.term >= TRAP { 0.01 } else { loop_weight(b.loop_id) as f32 };
        use_pos = block_end[bi]; use_writes = 0xffffffff;
        let first: i64 = block_seq[bi];
        var i = first + block_len[bi];
        // Writes up to the end of the block.
        if i > first { let v = seq[i - 1]; use_writes = writes_before[v] + (if writes_memory(ins[v].op) { 1 } else { 0 }); }
        exact = false;
        if b.cond != 0 && b.term == BR { use_branch(b.cond); }
        if b.term == SWITCH { use_here(b.cond); }
        // The blocks on the way take care of the other edges.
        if b.via != 0 { use_edge(vias[b.via].edge); }
        else if b.term == JMP { use_edge(b.e0); }
        else if b.term == BR { use_edge(b.e0); use_edge(b.e1); }
        else if b.term == SWITCH {
            for k in b.e1 { if k == 0 || args[(b.e0 as i64) + k] != args[(b.e0 as i64) + k - 1] { use_edge(args[(b.e0 as i64) + k]); } }
        }
        else if b.term == RET {
            var s: i64 = 0; var ni: i64 = 0; var nf: i64 = 0;
            for k in b.e1 {
                let v: i64 = args[(b.e0 as i64) + k];
                use_here(v);
                let loc = flat_loc(k, is_float(v), s, ni, nf, INCOMING);
                if hint[v] == NOWHERE && loc < 32 { hint[v] = (-2 - loc) as! i32; }
            }
        }
        while i > first {
            i -= 1;
            let v: i64 = seq[i];
            let x .= ins[v];
            let op: i64 = x.op;
            use_pos = start[v]; use_writes = writes_before[v];
            if home[v] == FOLDED { continue; }
            exact = !((op >= 0x28 && op <= 0x8a) || op == CALL || op == CALLI || op == CHECK || op == COPY || op == FILL || op == GSET || op == LOW);
            // Only dead values used it.
            if last[v] == 0 { uses[v] = 0; }
            if uses[v] == 0 && !is_effect(op) {
                uses[x.a] -= 1; uses[x.b] -= 1; uses[x.c] -= 1;
                continue;
            }
            if is_load(op) {
                if uses[v] == 0 && x.b == QUIET { x.op = 0x6a; uses[x.a] -= 1; uses[x.c] -= 1; continue; }
                weight[v] += use_weight;
                use_here(x.a); use_here(x.c);
                continue;
            }
            weight[v] += use_weight;
            if op == CALL || op == CALLI {
                var s: i64 = 0; var ni: i64 = 0; var nf: i64 = 0;
                for k in x.c {
                    let y: i64 = args[(x.b as i64) + k];
                    use_here(y);
                    let loc = flat_loc(k, is_float(y), s, ni, nf, OUTGOING);
                    if last[y] == use_pos { want(y, loc); }
                }
                let t = types[if op == CALL { funcs[x.imm] as i64 } else { x.imm }];
                out_words = max(max(out_words, s), t.nr * 2 - N_ARGS);
                if x.ty != 0 && uses[v] > 0 && hint[v] == NOWHERE { want(v, if is_float(v) { 16 } else { ARG_REGS[0] }); }
                if op == CALLI { use_here(x.a); }
                continue;
            }
            if op == WIDE { for k in x.c { use_here(args[(x.b as i64) + k]); } continue; }
            if op == PARAM { want(v, param_loc[x.imm]); continue; }
            if is_compare(op) { use_compare(v); continue; }
            if op == SELECT { use_cond(x.c); use_here(x.a); use_here(x.b); if hint[v] == NOWHERE { hint[v] = x.b as! i32; } continue; }
            if (op == 0x76 || op == 0x88) && turns(x.a, x.b) { home[x.a] = FOLDED; if hint[v] == NOWHERE { hint[v] = ins[x.a].a as! i32; } use_here(ins[x.a].a); continue; }
            if (op == BSWAP || op == LOW) && hint[v] == NOWHERE { hint[v] = x.a as! i32; }
            if (op == 0xac || (op >= 0xc0 && op <= 0xc4)) && load_signed(v) { continue; }
            if (op == 0x71 || op == 0x83) && drops_bits(x.a, x.b) && uses[x.b] == 1 && ins[x.b].bb == use_block { home[x.b] = FOLDED; use_here(x.a); use_here(ins[x.b].a); continue; }
            if (op == 0x71 || op == 0x83) && drops_bits(x.b, x.a) && uses[x.a] == 1 && ins[x.a].bb == use_block { let t = x.a; x.a = x.b; x.b = t; home[t] = FOLDED; use_here(x.a); use_here(ins[t].a); continue; }
            let wide = op >= 0x79;
            let k = op - (if wide { 0x79 } else { 0x67 });
            if op >= 0x67 && op <= 0x8a && k > 2 {
                if hint[v] == NOWHERE { hint[v] = x.a as! i32; }
                if k <= 4 && !is_const(x.a) && fold_carry(x.b) { use_here(x.a); continue; }
                if k == 3 && !is_const(x.b) && fold_carry(x.a) { let t = x.a; x.a = x.b; x.b = t; use_here(x.a); continue; }
                if k == 3 && wide && fold_sum(v) { continue; }
                if k == 3 && !is_const(x.b) {
                    // x + y * 2, 4 or 8
                    if fold_scale(x.b, wide) { use_here(x.a); continue; }
                    if fold_scale(x.a, wide) { let t = x.a; x.a = x.b; x.b = t; use_here(x.a); continue; }
                }
                if k <= 5 || (k >= 10 && k <= 12) {
                    let load: i64 = if wide { 0x29 } else { 0x28 };
                    if fold_load(x.b, load) { use_here(x.a); continue; }
                    if k != 4 && !is_const(x.b) && fold_load(x.a, load) { let t = x.a; x.a = x.b; x.b = t; use_here(x.a); continue; }
                }
            }
            if (op == 0x36 || op == 0x37) && fold_update(v) { continue; }
            if op == LANES && x.c == 0 && x.ty == V128 && (x.imm & (BY | BACK)) == 0 && x.imm != MOVE && fold_load(x.b, LOAD16) { use_here(x.a); continue; }
            use_here(x.a); use_here(x.b); use_here(x.c);
        }
        var phi: i64 = b.phis;
        while phi != 0 { if last[phi] == 0 { uses[phi] = 0; } phi = ins[phi].next; }
    }
}
fn writes_memory(op: i64) -> bool { return op == CALL || op == CALLI || (op >= 0x36 && op <= STORE16) || op == FILL || op == COPY || op == INIT || op == WIDE; }
// The sign extension of what was just read becomes a load of its own.
fn load_signed(v: i64) -> bool {
    let x .= ins[v]; let l: i64 = x.a; let o: i64 = ins[l].op;
    let size: i64 = if x.op == 0xac || x.op == 0xc4 { 4 } else if (x.op & 1) == 0 { 1 } else { 2 };
    if !is_load(o) || o == 0x2a || o == 0x2b { return false; }
    let _, bytes, _2 = load_type(o);
    if bytes != size || !fold_load(l, o) { return false; }
    let base: i64 = if x.op >= 0xc2 || size == 4 { 0x30 } else { 0x2c };
    x.op = (base + (if size == 4 { 4 } else if size == 2 { 2 } else { 0 })) as! u16;
    x.a = ins[l].a; x.b = ins[l].b; x.c = ins[l].c; x.imm = ins[l].imm;
    return true;
}
// A store of what was at the same address, changed by one operation.
fn fold_update(v: i64) -> bool {
    let x .= ins[v]; let y: i64 = x.b;
    let wide = x.op == 0x37;
    let k = ins[y].op as i64 - (if wide { 0x79 } else { 0x67 });
    if k != 3 && k != 4 && (k < 10 || k > 12) || uses[y] != 1 || ins[y].bb != use_block { return false; }
    for i in if k == 4 { 1 } else { 2 } {
        let l: i64 = if i == 0 { ins[y].a } else { ins[y].b }; let o: i64 = if i == 0 { ins[y].b } else { ins[y].a };
        let m .= ins[l];
        if m.op != (if wide { 0x29 } else { 0x28 }) || uses[l] != 1 || m.bb != use_block || writes_before[l] != use_writes || m.a != x.a || m.c != x.c || m.imm != x.imm { continue; }
        ins[y].a = l as! u32; ins[y].b = o as! u32;
        home[l] = FOLDED; home[y] = FOLDED;
        use_here(o); use_here(x.a); use_here(x.c);
        return true;
    }
    return false;
}
// x + y * 2^k + a constant is one instruction. Then c is where the other sum is, plus 1.
fn fold_sum(v: i64) -> bool {
    let x .= ins[v];
    for i in 2 {
        let s: i64 = if i == 0 { x.a } else { x.b }; let o: i64 = if i == 0 { x.b } else { x.a };
        let y .= ins[s];
        if y.op != 0x7c || uses[s] != 1 || y.bb != use_block || home[s] == FOLDED { continue; }
        let inner = is_const(y.b); let c: i64 = if inner { y.b } else { o };
        if !is_const(c) || inner && is_const(o) || !fits32(ins[c].imm) { continue; }
        home[s] = FOLDED;
        x.a = s as! u32; x.b = o as! u32; x.c = 1;
        // The part that can be doubled last.
        let p: i64 = y.a; let q: i64 = if inner { o } else { y.b };
        if !fold_scale(q, true) { use_here(q); }
        use_here(p);
        return true;
    }
    return false;
}
fn fold_scale(v: i64, wide: bool) -> bool {
    let x .= ins[v];
    if x.op != (if wide { 0x86 } else { 0x74 }) || uses[v] != 1 || !is_const(x.b) || ins[x.b].imm > 3 || x.bb != use_block { return false; }
    home[v] = FOLDED;
    use_here(x.a);
    return true;
}

// A bit that an addition or a difference takes from the carry flag: the sign of
// a number, or a < b without signs.
fn fold_carry(v: i64) -> bool {
    let x .= ins[v]; let o: i64 = x.op;
    let sign = (o == 0x88 && ins[x.b].op == CONST && ins[x.b].imm == 63) || (o == 0x76 && ins[x.b].op == CONST && ins[x.b].imm == 31);
    if !sign && o != 0x49 && o != 0x4b && o != 0x54 && o != 0x56 || uses[v] != 1 || x.bb != use_block { return false; }
    home[v] = FOLDED;
    use_here(x.a); use_here(x.b);
    return true;
}

// The slot of a value that is a source of this one, or the other way around, saves a move.
fn same_slot(v: i64, x: i64) -> bool {
    if saved[x] == 0 { return false; }
    let loc = SLOT - 1 + saved[x];
    if (if is_broad(loc) { broad[loc - BROAD] } else { slots[loc - SLOT] }) > start[v] { return false; }
    if is_broad(loc) { broad[loc - BROAD] = last[v]; } else { slots[loc - SLOT] = last[v]; }
    saved[v] = saved[x];
    return true;
}
fn new_slot(v: i64) -> i64 {
    let from = start[v]; let to = last[v];
    if ins[v].op == PHI {
        var e: i64 = blocks[ins[v].bb].edges; // none for a loop
        for _ in 8 {
            if same_slot(v, phi_ops[ins[v].imm + edges[e].idx]) { return SLOT - 1 + saved[v]; }
            e = edges[e].next;
            if e == 0 { break; }
        }
    }
    let h: i64 = hint[v];
    if h > 0 && ins[h].op == PHI && same_slot(v, h) { return SLOT - 1 + saved[v]; }
    if ins[v].ty == V128 { return BROAD + free_slot(broad, from, to); }
    return SLOT + free_slot(slots, from, to);
}
fn free_slot(all: u32[>..]&, from: i64, to: u32) -> i64 {
    let lo = if all.len > 24 { all.len - 24 } else { 0 };
    for i in lo..all.len { if all[i] <= from { all[i] = to; return i; } }
    all.push(to);
    return all.len - 1;
}
fn is_broad(loc: i64) -> bool { return loc >= BROAD && loc < INCOMING; }
fn all_slots() -> i64 { return slots.len + broad.len * 2; }
fn density(v: i64) -> f32 { return weight[v] / (last[v] - start[v] + 4); }

fn give(v: i64, r: i64) {
    // All results of a call arrive at the call, before old values come back.
    take(r, if ins[v].op == RESULT { now_call } else { start[v] });
    holder[r] = v as! u32; home[v] = r as! i32; busy[r] = last[v]; open[r] = 0; used_regs |= 1 << r; held |= 1 << r;
    // The first value that goes to a phi decides where the others and the phi would like to be.
    var h: i64 = hint[v];
    for _ in 6 {
        if h < 0 || ins[h].op != PHI || home[h] != NOWHERE { break; }
        let up: i64 = hint[h];
        hint[h] = (-2 - r) as! i32; h = up;
    }
}
fn free_at(r: i64, pos: i64) -> bool { return busy[r] <= pos; }
var lasting: u8[>..] = []; // 1 for values that others are computed from, 2 for those
var lent_to: u32[>..] = []; // where a register that was lent comes back
// Adding a constant again costs no more than reading the sum from a slot.
fn again(v: i64, pos: i64) -> bool {
    let x .= ins[v];
    if x.op != 0x7c || !is_const(x.b) || !fits32(ins[x.b].imm) || saved[v] != 0 || placed[v] != 0 || lasting[v] == 1 { return false; }
    if last[x.a] < last[v] || lasting[x.a] == 2 || lent_to[x.a] > pos { return false; }
    lasting[v] = 2; lasting[x.a] = 1;
    return true;
}
fn slot_of(v: i64) { if saved[v] == 0 { saved[v] = (new_slot(v) - SLOT + 1) as! u32; } }
// What holds a register has it up to a position and is in its slot from there.
fn take(r: i64, pos: i64) {
    let h: i64 = holder[r];
    if h == 0 { return; }
    if open[r] != 0 {
        let c .= copies[open[r]];
        if c.until > pos {
            c.until = pos as! u32;
            // Not read again in time: the first reader uses the slot instead.
            if c.load && read_at[r] == c.at { c.until = c.at - 1; }
        }
        open[r] = 0;
    }
    else if busy[r] > pos {
        var from = pos; var l = now_loop;
        // A loop comes back with the value in one place, so it is that for all of the loop.
        while l != 0 && ins[h].bb < loops[l].header { from = block_pos[loops[l].header]; l = loops[l].parent; }
        if !again(h, from) { slot_of(h); }
        until[h] = from as! u32;
        // Phis, parameters and results of a call arrive together.
        if ins[h].op == now_group { home[h] = (saved[h] + SLOT - 1) as! i32; }
    }
    holder[r] = 0; busy[r] = 0;
}
var now_group: i64 = -1; var now_call: i64 = 0; var now_loop: i64 = 0; var now_weight: f32 = 1.0; var now_end: i64 = 0; var now_end_of_block: i64 = 0;
// How much a register is worth to a value from here on: uses for its length.
fn worth(v: i64, pos: i64) -> f32 {
    let next: i64 = near[v];
    let soon = now_weight / ((if next > pos { min(next, now_end) } else { now_end }) - pos + 4);
    return if ins[v].bb < loops[now_loop].header { density(v) } else { max(soon, density(v)) };
}
// A register for a value that is worth this much, taken from one that is worth less. -1 if there is none.
fn find(allowed: i64, pos: i64, value: f32, reading: bool) -> i64 {
    var weakest: i64 = -1; var least = value;
    for i in if (allowed & 0xffff) != 0 { 12 } else { 14 } {
        let r: i64 = if (allowed & 0xffff) != 0 { INT_ORDER[i] } else { i + 16 };
        if r == ctx { continue; }
        if (((allowed & ~lent) >> r) & 1) == 0 || (reading && read_at[r] == pos) { continue; }
        if free_at(r, pos) { return r; }
        let w = if open[r] != 0 { now_weight / (busy[r] - pos + 4) } else { worth(holder[r], pos) };
        if w < least { least = w; weakest = r; }
    }
    return weakest;
}
// Registers that instructions behind `from` up to `end` use for themselves.
fn changed(from: i64, end: i64) -> i64 {
    let n = (div_sum[end] - div_sum[from]) as i64;
    return (if n >= WIDES { 0x3fff0000 } else { 0 }) | (if n % WIDES != 0 { 4 } else { 0 });
}
fn registers(float: bool, from: i64, to: i64) -> i64 {
    var allowed: i64 = if float { 0x3fff0000 } else { 0x7fec };
    let end = max(to - 1, from);
    allowed &= ~changed(from, end);
    if call_sum[end] != call_sum[from] { allowed &= CALLEE_SAVED; }
    return allowed;
}
// Puts a value that lives in a slot into a register as well, up to its next use.
fn copy_here(v: i64, pos: i64, load: bool) {
    if now_weight < 0.5 { return; }
    let next: i64 = near[v];
    let r = find(registers(is_float(v), pos, next), pos, now_weight / (next - pos + 4), load);
    if r < 0 { return; }
    take(r, if load { pos - 1 } else { pos });
    holder[r] = v as! u32; busy[r] = next as! u32; open[r] = copies.len as! u32; used_regs |= 1 << r; held |= 1 << r;
    read_at[r] = pos as! u32;
    copy_of[v] = copies.len as! u32;
    copies.push(Copy { at: pos as! u32, until: next as! u32, reg: r as! u32, value: v as! u32, load: load });
}

// A register whose value isn't read again on this path, for a value that goes
// to a phi at the end of the block. Other paths that need the old value come
// before the blocks that this one goes to, or a loop makes it again.
var lent: i64 = 0; var lender: u32[32] = [0; 32]; var lend_until: i64 = 0; var lend_from: i64 = 0;
fn lend_edge(b: i64, e: i64) {
    let to: i64 = edges[e].to;
    if to > b { lend_until = min(lend_until, block_pos[to]); } else { lend_from = max(lend_from, to); }
}
fn lend(v: i64, r: i64) -> bool {
    let h: i64 = holder[r]; let o: i64 = ins[v].op;
    if lasting[h] != 0 { return false; }
    // Behind a call, the old values come back into their registers.
    if o == CALL || o == CALLI || o == RESULT { return false; }
    if last[v] != now_end_of_block || open[r] != 0 || ((lent >> r) & 1) != 0 || near[h] <= now_end || last[h] >= lend_until || ins[h].bb < lend_from { return false; }
    lent_to[h] = now_end_of_block as! u32;
    held |= 1 << r; lent |= 1 << r; lender[r] = h as! u32;
    holder[r] = v as! u32; home[v] = r as! i32; busy[r] = last[v];
    return true;
}
fn place(v: i64) {
    now_group = if ins[v].op == PHI || ins[v].op == PARAM || ins[v].op == RESULT { ins[v].op } else { -1 };
    let pos: i64 = start[v];
    let best = registers(is_float(v), pos, last[v]);
    // A register that saves a move.
    var h: i64 = hint[v];
    if h != NOWHERE {
        // Through values that have no place yet.
        for _ in 6 { if h < 0 || home[h] != NOWHERE || hint[h] == NOWHERE || hint[h] == v { break; } h = hint[h]; }
        let r: i64 = if h < 0 { -2 - h } else { home[h] };
        if r >= 0 && r < 32 && ((best >> r) & 1) != 0 && free_at(r, pos) { give(v, r); return; }
        if r >= 0 && r < 32 && ((best >> r) & 1) != 0 && lend(v, r) { return; }
        if !is_float(v) && ins[v].op != PHI && ins[v].a != 0 {
            let q: i64 = home[ins[v].a];
            if q >= 0 && q < 32 && ((best >> q) & 1) != 0 && free_at(q, pos) { give(v, q); return; }
        }
    }
    if best != 0 {
        let r = find(best, pos, worth(v, pos), false);
        if r >= 0 { give(v, r); return; }
    }
    // Reload it after every call if it is used more often than that.
    let calls = (call_sum[max(last[v] as i64 - 1, pos)] - call_sum[pos]) as i64;
    if again(v, pos) { home[v] = AGAIN; return; }
    slot_of(v);
    if calls > 0 && weight[v] > (calls as f32) * 1.5 + 2.0 {
        let allowed: i64 = (if is_float(v) { 0x3fff0000 } else { 0xfcc }) & ~changed(pos, max(last[v] as i64 - 1, pos));
        for r in 32 { if (((allowed & ~lent) >> r) & 1) != 0 && free_at(r, pos) { give(v, r); return; } }
    }
    home[v] = (saved[v] + SLOT - 1) as! i32;
    if ins[v].op != PHI && ins[v].op != PARAM && ins[v].op != RESULT && near[v] <= now_end { copy_here(v, pos, false); }
}
// The values that the instruction here reads: brings those back into
// registers that are read again in this block.
fn reads_here(t: i64&, pos: i64) {
    let from = t;
    while t > 0 && touched[t - 1].at == pos {
        t -= 1;
        var x = touched[t];
        near[x.value] = if x.next != 0 { x.next } else { 0x7fffffff };
        if x.next > now_end { x.next = 0; touched[t].next = 0; }
        let h: i64 = home[x.value];
        if h < 32 && h >= 0 && until[x.value] > pos { read_at[h] = pos as! u32; earned[x.value] += now_weight; continue; }
        if lasting[x.value] == 2 { x.next = 0; touched[t].next = 0; continue; }
        let c: i64 = copy_of[x.value];
        if c != 0 && copies[c].until >= pos {
            let r: i64 = copies[c].reg;
            read_at[r] = pos as! u32;
            if x.next != 0 && open[r] == c { copies[c].until = x.next; busy[r] = x.next; }
        }
    }
    for i in t..from {
        let x .= touched[i];
        let h: i64 = home[x.value]; let c: i64 = copy_of[x.value];
        if x.next == 0 || h < 32 && until[x.value] > pos || c != 0 && copies[c].until >= pos { continue; }
        copy_here(x.value, pos, true);
    }
}
// A phi that soon loses its register costs a load and a store at every jump to
// its block. If it isn't read more often than that, it is in its slot all along.
var earned: f32[>..] = []; var arrivals: f32[>..] = [];
fn settle_phis() {
    arrivals.clear(); arrivals.resize(blocks.len, 0.0);
    for i in 1..edges.len {
        let x .= edges[i];
        if x.to != 0 { arrivals[x.to] += loop_weight(blocks[x.from].loop_id) as f32; }
    }
    for b, i in blocks {
        var phi: i64 = b.phis;
        while phi != 0 {
            if saved[phi] != 0 && home[phi] >= 0 && home[phi] < 32 && earned[phi] < arrivals[i] { home[phi] = (saved[phi] + SLOT - 1) as! i32; }
            phi = ins[phi].next;
        }
    }
}
fn allocate() {
    saved.clear(); saved.resize(ins.len, 0); slots.clear(); broad.clear(); reloads.clear();
    until.clear(); until.resize(ins.len, 0xffffffff); copies.clear(); copies.push(Copy { at: 0, until: 0, reg: 0, value: 0, load: false });
    copy_of.clear(); copy_of.resize(ins.len, 0); lasting.clear(); lasting.resize(ins.len, 0); lent_to.clear(); lent_to.resize(ins.len, 0); earned.clear(); earned.resize(ins.len, 0.0);
    used_regs = 0; held = 0;
    for i in 32 { holder[i] = 0; busy[i] = 0; open[i] = 0; read_at[i] = 0; }
    var t = touched.len;
    for bi in blocks.len { let b .= blocks[bi];
        now_loop = b.loop_id; now_end = chain_end[bi]; now_end_of_block = block_end[bi];
        lend_until = 1 << 40; lend_from = 0;
        var via = b.via;
        while via != 0 { lend_edge(bi, vias[via].edge); via = vias[via].rest; }
        if b.term == JMP { lend_edge(bi, b.e0); } else if b.term == BR { lend_edge(bi, b.e0); lend_edge(bi, b.e1); } else { lend_until = 0; } now_weight = if b.term >= TRAP { 0.01 } else { loop_weight(b.loop_id) as f32 };
        var phi: i64 = b.phis;
        while phi != 0 { if uses[phi] > 0 { place(phi); } phi = ins[phi].next; }
        let first: i64 = block_seq[bi];
        for i in first..first + block_len[bi] {
            let v: i64 = seq[i];
            let op = ins[v].op;
            let pos: i64 = start[v];
            if t > 0 && touched[t - 1].at == pos { reads_here(t, pos); }
            if op == CALL || op == CALLI { now_call = pos; }
            if (op == CALL || op == CALLI) && goes_on(v) {
                var m = held & ~CALLEE_SAVED;
                while m != 0 {
                    let r = ctz(m as! u64);
                    m &= m - 1;
                    let h = holder[r];
                    if h == 0 || busy[r] <= pos { held &= ~(1 << r); continue; }
                    if open[r] != 0 { take(r, pos); }
                    else if saved[h] != 0 { reloads.push(Reload { at: pos as! u32, reg: r as! u32, value: h }); }
                }
            } else if is_div(op) && open[2] != 0 && busy[2] > pos { take(2, pos); }
            else if op == WIDE { for r in 16..30 { if open[r] != 0 && busy[r] > pos { take(r, pos); } } }
            if uses[v] > 0 && ins[v].ty != 0 && home[v] == NOWHERE { place(v); }
        }
        while t > 0 && touched[t - 1].at <= block_end[bi] { reads_here(t, touched[t - 1].at); }
        while lent != 0 { let r = ctz(lent as! u64); lent &= lent - 1; holder[r] = lender[r]; busy[r] = last[holder[r]]; held |= 1 << r; }
    }
    settle_phis();
}
