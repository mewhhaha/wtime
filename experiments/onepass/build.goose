// Wasm bytes to values, in one pass over the body, after the scan.
import std;
import wasm;
import scan;
import ir;
import range;
import fold;
import lanes;

struct Frame {
    kind: u8, height: u32, bb: u32, edges: u32 = 0, tail: u32 = 0, count: u32 = 0,
    type_at: u32 = 0, np: u32 = 0, results: u32 = 0, nr: u32 = 0,
    time: u32, touched: u32, id: u32, mask: u32, seq: u32, loop_id: u32 = 0, no: u32 = 0, params: u32 = 0, alive: bool,
}
const F_BLOCK: i64 = 0; const F_LOOP: i64 = 1; const F_IF: i64 = 2; const F_ELSE: i64 = 3;
const F_IF_TRUE: i64 = 4; // the condition is known: only one part exists
const F_IF_FALSE: i64 = 5;
const F_TRY: i64 = 6;
// A try_table around the code here: its catches in the source, and the edges of
// what is thrown in it, up to now.
struct Try { frame: i64, catches: i64, edges: u32 = 0, tail: u32 = 0, count: u32 = 0 }
var tries: Try[>..] = [];

struct Lazy { bb: u32, variable: u32, start: u32, done: u32, lo: i64, hi: i64 }
struct Pend { phi: u32, variable: i32, start: u32, next: u32 }
struct Cached { address: u32 = 0, offset: i64 = 0, op: u32 = 0, value: u32 = 0, seq: u32 = 0 }

const LAZY: u32 = 0x80000000;

var st: u32[>..] = [];
var frames: Frame[>..] = [];
var var_ty: u8[>..] = [];
var latest: u32[>..] = []; // the last definition of each variable
var dval: u32[>..] = [];
// The definition before each one of the same variable, and one far before, so
// that finding the one at a time takes few steps however many there are.
struct Back { prev: u32, far: u32, depth: u32 }
var back_to: Back[>..] = [];
var lazies: Lazy[>..] = [];
var pends: Pend[>..] = [];
struct Bound { variable: i64, lo: i64, hi: i64 }
var bounds: Bound[>..] = [];
var frame_ids: i64 = 0;
var alive = true;

var loop_no: i64 = 0;

var cache: Cached[16] = [Cached {}; 16];
var cache_mask: i64 = 0; var cache_seq: i64 = 0; var cache_next: i64 = 0;

fn set_var(v: i64, value: i64) {
    let before = latest[v];
    latest[v] = dval.len as! u32;
    define(value as! u32, before);
    let f = frames[frames.len - 1].id;
    if listed[v] != f { touches.push(Touch { variable: v as! u32, before: listed[v] }); listed[v] = f; }
}
fn define(value: u32, before: u32) {
    let a = back_to[before];
    let b = back_to[a.far];
    let far = if a.depth + back_to[b.far].depth == b.depth * 2 { b.far } else { before };
    dval.push(value); back_to.push(Back { prev: before, far: far, depth: a.depth + 1 });
}
fn def_at(from: i64, time: i64) -> i64 {
    var d = from;
    while d > time { let x = back_to[d]; d = if x.far > time { x.far } else { x.prev }; }
    return d;
}
recursive fn def_value(d: i64) -> i64 {
    let x = dval[d];
    if (x & LAZY) == 0 { return x; }
    let r = resolve((x & 0x7fffffff) as i64);
    dval[d] = r as! u32;
    return r;
}
fn new_phi(bb: i64, ty: i64, bits: i64) -> i64 {
    let id = mk(PHI, ty, bits, 0, 0, 0, -1, bb);
    let b .= blocks[bb];
    if b.last_phi == 0 { b.phis = id as! u32; } else { ins[b.last_phi].next = id as! u32; }
    b.last_phi = id as! u32;
    return id;
}
// Fills in what the jumps back give a loop's phi.
recursive fn close_phi(l: i64, pend: i64) {
    var e: i64 = loops[l].edges;
    let v: i64 = pends[pend].variable;
    while e != 0 {
        if v >= 0 { let _ = def_value(def_at(latest[v], edges[e].time)); }
        e = edges[e].next;
    }
    let phi = pends[pend].phi;
    let at = phi_ops.len;
    phi_ops.push(ins[phi].a); // counted when the phi was made
    e = loops[l].edges;
    while e != 0 {
        let x: i64 = if v >= 0 { def_value(def_at(latest[v], edges[e].time)) } else { args[edges[e].args - v - 1] };
        use(x);
        phi_ops.push(x as! u32);
        e = edges[e].next;
    }
    ins[phi].imm = at;
}
fn loop_phi(l: i64, v: i64, ty: i64, first: i64) -> i64 {
    let phi = new_phi(loops[l].header, ty, if ty == I32 { 32 } else { 64 });
    use(first);
    ins[phi].a = first as! u32;
    let id = pends.len as! u32;
    pends.push(Pend { phi: phi as! u32, variable: v as! i32, start: 0, next: 0 });
    let x .= loops[l];
    if !x.closed {
        if x.pend_tail == 0 { x.pend = id; } else { pends[x.pend_tail].next = id; }
        x.pend_tail = id;
    }
    return phi;
}
recursive fn resolve(index: i64) -> i64 {
    let z = lazies[index];
    if z.done != 0 { return z.done; }
    let b: i64 = z.bb; let v: i64 = z.variable;
    let l: i64 = blocks[b].loop_id;
    if l != 0 && loops[l].header == b {
        let first = def_value(z.start);
        // Finding it can have resolved this one.
        if lazies[index].done != 0 { return lazies[index].done; }
        let phi = loop_phi(l, v, var_ty[v], first);
        lazies[index].done = phi as! u32;
        note(phi, b, z.lo, z.hi);
        if loops[l].closed { close_phi(l, pends.len - 1); }
        return phi;
    }
    var e: i64 = blocks[b].edges;
    var same: i64 = -1; var bits: i64 = 0;
    while e != 0 {
        let x = def_value(def_at(z.start, edges[e].time));
        if same == -1 { same = x; } else if same != x { same = 0; }
        bits = max(bits, ins[x].bits as i64);
        e = edges[e].next;
    }
    if lazies[index].done != 0 { return lazies[index].done; }
    if same > 0 { lazies[index].done = same as! u32; return same; }
    let phi = new_phi(b, var_ty[v], bits);
    lazies[index].done = phi as! u32;
    ins[phi].imm = phi_ops.len;
    e = blocks[b].edges;
    while e != 0 {
        let x = def_value(def_at(z.start, edges[e].time));
        use(x);
        phi_ops.push(x as! u32);
        e = edges[e].next;
    }
    return phi;
}
fn get_var(v: i64) -> i64 { return def_value(latest[v]); }

fn new_edge(from: i64) -> i64 {
    edges.push(Edge { from: from as! u32, time: (dval.len - 1) as! u32, args: args.len as! u32, mask: cache_mask as! u32, seq: cache_seq as! u32 });
    return edges.len - 1;
}
fn edge_to(from: i64, to: i64) -> i64 {
    let e = new_edge(from);
    edges[e].to = to as! u32;
    blocks[to].preds = 1;
    return e;
}
fn label_arity(f: i64) -> i64 { return if frames[f].kind == F_LOOP { frames[f].np } else { frames[f].nr }; }
// An edge to a label takes the label's values along, which stay on the stack.
fn label_edge(f: i64, from: i64) -> i64 {
    let id = new_edge(from);
    let n = label_arity(f);
    for i in n { args.push(st[st.len - n + i]); }
    let x .= frames[f];
    if x.kind == F_LOOP {
        let l .= loops[x.loop_id];
        edges[id].to = l.header;
        edges[id].idx = blocks[l.header].preds;
        blocks[l.header].preds += 1;
        if l.tail == 0 { l.edges = id as! u32; } else { edges[l.tail].next = id as! u32; }
        l.tail = id as! u32;
        return id;
    }
    add_edge(id, x.edges, x.tail, x.count);
    return id;
}
fn add_edge(id: i64, first: u32&, tail: u32&, count: u32&) {
    edges[id].idx = count;
    count += 1;
    if tail == 0 { first = id as! u32; } else { edges[tail].next = id as! u32; }
    tail = id as! u32;
}
fn end_block(term: i64, condition: i64, e0: i64, e1: i64) {
    var cond = condition;
    if term == BR && uses[cond] > 0 && !(ins[cond].bb < loops[cur_loop].header) {
        // Comparing again costs less than a register for the result.
        let x .= ins[cond];
        if (x.op >= 0x45 && x.op <= 0x66) || ((x.op == 0x71 || x.op == 0x83) && is_const(x.b)) {
            cond = effect(x.op, x.ty, x.bits, x.a, x.b, 0, 0);
        }
    }
    let b .= blocks[cur];
    b.term = term as! u8; b.cond = cond as! u32; b.e0 = e0 as! u32; b.e1 = e1 as! u32;
    if cond != 0 { use(cond); }
}

fn block_type(f: Frame&) {
    let t = sleb(33);
    if t == -64 { return; }
    if t >= 0 { let x = types[t]; f.type_at = x.params as! u32; f.np = x.np as! u32; f.results = x.results as! u32; f.nr = x.nr as! u32; return; }
    let ty = val_type(t & 127);
    // The first five types are the single results.
    f.results = (ty - 1) as! u32; f.nr = 1;
}
fn push_frame(kind: i64) -> i64 {
    frame_ids += 1;
    var f = Frame { kind: kind as! u8, height: 0, bb: cur as! u32, time: (dval.len - 1) as! u32, touched: touches.len as! u32,
        id: frame_ids as! u32, mask: cache_mask as! u32, seq: cache_seq as! u32, alive: alive };
    block_type(f);
    frames.push(f);
    return frames.len - 1;
}
// Gives the variables that changed in the frame the values they had at a time.
fn rewind(f: i64, time: i64) {
    for i in (frames[f].touched as i64)..touches.len {
        let v = touches[i].variable;
        let d = def_at(latest[v], time);
        if d != latest[v] { let before = latest[v]; latest[v] = dval.len as! u32; define(dval[d], before); }
    }
}
fn pop_frame() {
    let f = frames[frames.len - 1];
    let outer: u32 = if frames.len > 1 { frames[frames.len - 2].id } else { 0 };
    var keep: i64 = f.touched;
    for i in (f.touched as i64)..touches.len {
        let t = touches[i];
        if t.before != outer { touches[keep] = t; keep += 1; }
        listed[t.variable] = outer;
    }
    touches.resize(keep, Touch { variable: 0, before: 0 });
    frames.pop_n(1);
}
fn common_dom(x: i64, y: i64) -> i64 {
    var a = x; var b = y;
    while a != b {
        if blocks[a].depth < blocks[b].depth { let t = a; a = b; b = t; }
        // Up from the deeper one, far while that stays below the other.
        let d: i64 = blocks[b].depth; let far: i64 = blocks[a].far;
        if blocks[far].depth >= d && blocks[a].depth > d { a = far; }
        else if blocks[a].depth > d { a = blocks[a].idom; }
        else if far != blocks[b].far { a = far; b = blocks[b].far; }
        else { a = blocks[a].idom; b = blocks[b].idom; }
    }
    return a;
}

// Starts the block after a label from the jumps to it.
fn join(fi: i64) {
    let f = frames[fi];
    st.resize(f.height, 0);
    let first: i64 = f.edges;
    if first == 0 { alive = false; return; }
    alive = true;
    var idom: i64 = edges[first].from;
    var e: i64 = edges[first].next;
    var mask = edges[first].mask;
    while e != 0 { idom = common_dom(idom, edges[e].from); mask &= edges[e].mask; e = edges[e].next; }
    let b = new_block(idom);
    blocks[b].preds = f.count; blocks[b].edges = f.edges;
    e = first;
    while e != 0 { edges[e].to = b as! u32; e = edges[e].next; }
    if f.count == 1 {
        rewind(fi, edges[first].time);
        cache_mask = older(mask, edges[first].seq);
        for i in f.nr { st.push(args[(edges[first].args as i64) + i]); }
        return;
    }
    cache_mask = older(mask, f.seq);
    for i in (f.touched as i64)..touches.len {
        let v: i64 = touches[i].variable;
        let before = latest[v];
        var value: u32 = 0;
        if v < nlocals {
            value = LAZY | (lazies.len as! u32);
            lazies.push(Lazy { bb: b as! u32, variable: v as! u32, start: before, done: 0, lo: 0 - FAR, hi: FAR });
        } else {
            // Loading a global again is cheaper than a register for it.
            value = dval[def_at(before, edges[first].time)];
            e = edges[first].next;
            while e != 0 { if dval[def_at(before, edges[e].time)] != value { value = 0; } e = edges[e].next; }
        }
        latest[v] = dval.len as! u32; define(value, before);
    }
    for i in f.nr {
        if tys[(f.results as i64) + i] == V128 && !whole { let lo = result_phi(b, first, i, 1); let hi = result_phi(b, first, i, 2); st.push(pair(lo, hi) as! u32); }
        else { st.push(result_phi(b, first, i, 0) as! u32); }
    }
}
fn result_part(e: i64, i: i64, part: i64) -> i64 {
    let x: i64 = args[edges[e].args + i];
    return if part == 0 { x } else if part == 1 { ins[x].a } else { ins[x].b };
}
fn result_phi(b: i64, first: i64, i: i64, part: i64) -> i64 {
    var e = first; var same: i64 = -1; var bits: i64 = 0;
    while e != 0 {
        let x = result_part(e, i, part);
        if same == -1 { same = x; } else if same != x { same = 0; }
        bits = max(bits, ins[x].bits as i64);
        e = edges[e].next;
    }
    if same > 0 { return same; }
    let phi = new_phi(b, ins[result_part(first, i, part)].ty, bits);
    ins[phi].imm = phi_ops.len;
    e = first;
    while e != 0 { let x = result_part(e, i, part); use(x); phi_ops.push(x as! u32); e = edges[e].next; }
    return phi;
}

fn older(mask: i64, seq: i64) -> i64 {
    var m = mask; var r: i64 = 0;
    while m != 0 {
        let i = ctz(m as! u64);
        m &= m - 1;
        if cache[i].seq <= seq { r |= 1 << i; }
    }
    return r;
}
fn cache_put(address: i64, offset: i64, op: i64, value: i64) {
    cache_seq += 1;
    let i = cache_next & 15;
    cache_next += 1;
    cache[i] = Cached { address: address as! u32, offset: offset, op: op as! u32, value: value as! u32, seq: cache_seq as! u32 };
    cache_mask |= 1 << i;
}
fn cache_find(address: i64, offset: i64, op: i64) -> i64 {
    var m = cache_mask;
    while m != 0 {
        let i = ctz(m as! u64);
        m &= m - 1;
        let c .= cache[i];
        if c.address == address && c.offset == offset && c.op == op { return c.value; }
    }
    return 0;
}
fn cache_store(address: i64, offset: i64, bytes: i64) {
    var m = cache_mask;
    while m != 0 {
        let i = ctz(m as! u64);
        m &= m - 1;
        let c .= cache[i];
        let _, n, _ = load_type(c.op);
        if c.address != address || (c.offset < offset + bytes && offset < c.offset + n) { cache_mask &= ~(1 << i); }
    }
}

fn safe(v: i64) -> bool {
    if ins[v].bits <= safe_bits { return true; }
    let lo, hi = span(v, 3);
    return lo >= 0 && hi < (1 << safe_bits);
}
fn check_address(v: i64) {
    if safe(v) { return; }
    let _ = effect(CHECK, 0, 0, v, 0, 0, 0);
    note(v, cur, 0, limit);
    if ins[v].op == 0x7c && is_const(ins[v].b) {
        let c = ins[ins[v].b].imm;
        if c > 0 - FAR / 2 && c < FAR / 2 { note(ins[v].a, cur, 0 - c, limit - c); }
    }
}
fn was_checked(v: i64) -> bool {
    var f: i64 = fact_of[v];
    while f != 0 { if facts[f].lo == 0 && facts[f].hi == limit { return true; } f = facts[f].next; }
    return false;
}
// Which memory the instruction here uses: 0 the guest's own, others the host's.
var which: i64 = 0;
fn memarg() -> i64 { which = if u() >= 64 { u() } else { 0 }; return u64_leb(); }
// Where a memory of the host is, counted from the guest's, and its length. Both
// stay the same while the guest runs.
fn view(k: i64, i: i64) -> i64 { return gvn_find(GGET, I64, if i == 0 { 64 } else { 33 }, 0, 0, 0, cell(views[k - 1].cell + i)); }
fn unsigned(v: i64) -> i64 { return if ins[v].ty == I32 { convert(0xad, v) } else { v }; }
fn view_address(value: i64, offset: i64, bytes: i64) -> Place {
    let v = unsigned(value);
    let _ = effect(CHECK, 0, 0, arith(3, true, v, num(offset + bytes)), view(which, 1), 0, 0);
    let far = offset >= 0x7fffff00;
    let base = arith(3, true, v, view(which, 0));
    let at = if far { arith(3, true, base, num(offset)) } else { base };
    return Place { base: at, index: 0, imm: if far { 0 } else { offset }, key: at, offset: if far { 0 } else { offset } };
}
// The real place of n bytes of a memory, for a copy between memories.
fn view_part(k: i64, value: i64, n: i64) -> i64 {
    let v = unsigned(value);
    let end = if k > 0 { view(k, 1) } else { arith(13, true, unsigned(memory_size()), num(mem_shift)) };
    if k == 0 && mem64 { let _ = effect(CHECK, 0, 0, v, end, 0, 0); }
    let _ = effect(CHECK, 0, 0, arith(3, true, v, n), end, 0, 0);
    return if k > 0 { arith(3, true, v, view(k, 0)) } else { v };
}
fn memory_size() -> i64 {
    var x: i64 = dval[latest[nvars - 1]];
    if x == 0 { x = effect(MEMSIZE, if mem64 { I64 } else { I32 }, 64 - mem_shift, 0, 0, 0, 0); set_var(nvars - 1, x); }
    return x;
}
// The memory operand base + index * 2^scale + offset. A base of 0 is the start
// of the memory, others are HOST values if there is an index.
struct Place { base: i64, index: i64, imm: i64, key: i64, offset: i64 }
// Sums are for the instruction to make, but not where they could wrap around.
// Makes sure that the address is one that faults if it is outside of the memory.
fn address(value: i64, offset: i64, bytes: i64) -> Place {
    if which > 0 { return view_address(value, offset, bytes); }
    var v = value; var off = offset;
    while ins[v].op == 0x7c && is_const(ins[v].b) {
        let c = ins[ins[v].b].imm;
        if c < 0 || off + c >= 0x7fffff00 || !safe(ins[v].a) { break; }
        off += c;
        v = ins[v].a;
    }
    check_address(v);
    if off < 0 || off >= 0x7fffff00 {
        if off < 0 || off > (1 << 42) { fail("offset is too large at", p); }
        v = arith(3, true, v, iconst(I64, off));
        off = 0;
    }
    if is_const(v) { return Place { base: v, index: 0, imm: off, key: v, offset: off }; }
    let whole = v; let more = off;
    // The address is right, so its parts can be anything.
    if ins[v].op == 0x7c && is_const(ins[v].b) && fits32(off + ins[ins[v].b].imm) {
        off += ins[ins[v].b].imm;
        v = ins[v].a;
    }
    var base = v; var index: i64 = 0; var scale: i64 = 0;
    let x .= ins[v];
    // What was compared is in a register.
    if was_checked(whole) { return Place { base: whole, index: 0, imm: more, key: v, offset: off }; }
    if x.op == 0x7c && !is_const(x.b) {
        // The part from outside of the loop is the base.
        let head: i64 = loops[cur_loop].header;
        if cur_loop != 0 && x.bb >= head {
            if ins[x.a].bb < head { base = x.a; index = x.b; } else if ins[x.b].bb < head { base = x.b; index = x.a; }
        }
        if index != 0 { base = gvn_find(HOST, I64, 64, base, 0, 0, 0); }
    } else if x.op == 0x86 && is_const(x.b) && ins[x.b].imm <= 3 { base = 0; index = v; }
    if index != 0 && ins[index].op == 0x86 && is_const(ins[index].b) && ins[ins[index].b].imm <= 3 { scale = ins[ins[index].b].imm; index = ins[index].a; }
    return Place { base: base, index: index, imm: (off & 0xffffffff) | (scale << 40), key: v, offset: off };
}
fn load(op: i64, value: i64, offset: i64) -> i64 {
    let ty, bytes, bits = load_type(op);
    let a = address(value, offset, bytes);
    let hit = cache_find(a.key, a.offset, op);
    if hit != 0 { return hit; }
    let r = effect(op, ty, bits, a.base, 0, a.index, a.imm);
    cache_put(a.key, a.offset, op, r);
    return r;
}
fn store(op: i64, value: i64, offset: i64, what: i64) {
    let n = store_bytes(op);
    let a = address(value, offset, n);
    var x = what;
    if n < 8 && op != 0x38 {
        while true {
            let o: i64 = ins[x].op;
            if o == 0xa7 || (o == 0xac && n <= 4) { x = ins[x].a; }
            else if (o == 0x71 || o == 0x83) && is_const(ins[x].b) {
                let low: i64 = (1 << (n * 8)) - 1;
                if (ins[ins[x].b].imm & low) != low { break; }
                x = ins[x].a;
            } else { break; }
        }
    }
    let _ = effect(op, 0, 0, a.base, x, a.index, a.imm);
    cache_store(a.key, a.offset, n);
    let full: i64 = if op == 0x36 { 0x28 } else if op == 0x37 { 0x29 } else if op == 0x38 { 0x2a } else if op == 0x39 { 0x2b } else if op == STORE16 { LOAD16 }
        else if (op == 0x3a || op == 0x3c) && ins[what].bits <= 8 { op - 0x3a + 0x2d - (if op == 0x3c { -2 } else { 0 }) }
        else { 0 };
    if full != 0 { cache_put(a.key, a.offset, full, what); }
}

// A number that the program puts together from bytes, in one or the other
// order, is read at once. The reads of its parts go away.
struct Bytes { load: u32, at: i32, size: u8, swapped: bool, address: u32, offset: i64 }
var whole_of: Bytes[>..] = [];
recursive fn bytes_in(v: i64, shift: i64) -> bool {
    let x .= ins[v]; let o: i64 = x.op;
    if o == 0x72 || o == 0x84 { return bytes_in(x.a, shift) && bytes_in(x.b, shift); }
    if (o == 0x74 || o == 0x86) && is_const(x.b) { return bytes_in(x.a, shift + ins[x.b].imm); }
    if o == 0xad { return bytes_in(x.a, shift); }
    var l = v; var swapped = false;
    if o == BSWAP { l = x.a; swapped = true; }
    else if (o == 0x76 || o == 0x88) && is_const(x.b) && ins[x.b].imm == 16 && ins[x.a].op == BSWAP && ins[ins[x.a].a].bits == 16 { l = ins[x.a].a; swapped = true; }
    let op: i64 = ins[l].op;
    let n: i64 = if op == 0x2d || op == 0x31 { 1 } else if op == 0x2f || op == 0x33 { 2 } else if op == 0x28 || op == 0x35 { 4 } else { 0 };
    if n == 0 || swapped && o == BSWAP && n != 4 || (shift & 7) != 0 || whole_of.len == 8 { return false; }
    // What is still in the cache is still in the memory.
    var m = cache_mask;
    while m != 0 {
        let i = ctz(m as! u64);
        m &= m - 1;
        let c .= cache[i];
        if c.value != l || c.op != op { continue; }
        whole_of.push(Bytes { load: l as! u32, at: (shift >> 3) as! i32, size: n as! u8, swapped: swapped, address: c.address, offset: c.offset });
        return true;
    }
    return false;
}
fn join_bytes(a: i64, b: i64, wide: bool) -> i64 {
    whole_of.clear();
    if !bytes_in(a, 0) || !bytes_in(b, 0) { return 0; }
    var n: i64 = 0; var seen: i64 = 0; var low: i64 = 0;
    for x, i in whole_of {
        n += x.size;
        seen |= ((1 << x.size) - 1) << x.at;
        if x.offset < whole_of[low].offset { low = i; }
    }
    if (n != 2 && n != 4 && n != 8) || seen != (1 << n) - 1 || n > (if wide { 8 } else { 4 }) { return 0; }
    let first = whole_of[low];
    let swapped = first.at as i64 + first.size == n;
    if !swapped && first.at != 0 { return 0; }
    for x in whole_of {
        let at: i64 = x.at; let size: i64 = x.size;
        let place = if swapped { n - at - size } else { at };
        if x.address != first.address || x.offset - first.offset != place || (size > 1 && x.swapped != swapped) { return 0; }
    }
    for x in whole_of { if !passes(x.load, false) { return 0; } }
    for x in whole_of { let _ = passes(x.load, true); ins[x.load].b = QUIET as! u32; }
    let op: i64 = if n == 8 { 0x29 } else if n == 4 { if wide && !swapped { 0x35 } else { 0x28 } } else if wide && !swapped { 0x33 } else { 0x2f };
    let l = ins[first.load];
    var r = cache_find(first.address, first.offset, op);
    if r == 0 {
        r = effect(op, if op == 0x28 || op == 0x2f { I32 } else { I64 }, n * 8, l.a, 0, l.c, l.imm);
        cache_put(first.address, first.offset, op, r);
    }
    if !swapped { return r; }
    r = gvn_find(BSWAP, if n == 8 { I64 } else { I32 }, if n == 8 { 64 } else { 32 }, r, 0, 0, 0);
    if n == 2 { r = arith(15, false, r, iconst(I32, 16)); }
    return if wide && n < 8 { convert(0xad, r) } else { r };
}
// Whether nothing happens between a load and here but tests that end the
// program. Those paths get a read of their own, as it could be a wrong address.
fn passes(l: i64, change: bool) -> bool {
    var b = cur;
    for _ in 8 {
        var v: i64 = if b == ins[l].bb { ins[l].next } else { blocks[b].first };
        for _ in 65 {
            if v == 0 { break; }
            let o: i64 = ins[v].op;
            if !(o == CHECK || is_load(o) || o == SELECT || o == BSWAP || o == LOW || (o >= 0x45 && o <= 0x6c) || (o >= 0x71 && o <= 0x7e) || (o >= 0x83 && o <= 0xa7) || o == 0xac || o == 0xad || (o >= 0xb2 && o <= 0xc4)) { return false; }
            v = ins[v].next;
        }
        if v != 0 { return false; }
        if b == ins[l].bb { return true; }
        let p: i64 = blocks[b].idom;
        if blocks[b].preds != 1 || loops[blocks[b].loop_id].header == b || blocks[p].term != BR { return false; }
        let t: i64 = edges[blocks[p].e0].to; let f: i64 = edges[blocks[p].e1].to;
        let out = if t == b { f } else { t };
        if !blocks[out].cold || blocks[out].preds != 1 { return false; }
        if change {
            let x = ins[l];
            use(x.a); use(x.c);
            let g = mk(x.op, x.ty, x.bits, x.a, 0, x.c, x.imm, out);
            ins[g].next = blocks[out].first;
            blocks[out].first = g as! u32;
            if blocks[out].last == 0 { blocks[out].last = g as! u32; }
        }
        b = p;
    }
    return false;
}

fn cond_value(v: i64) -> i64, bool {
    var c = v; var neg = false;
    while true {
        let x .= ins[c];
        let o: i64 = x.op;
        if o == 0x45 || o == 0x50 { c = x.a; neg = !neg; continue; }
        let k = if o >= 0x46 && o <= 0x4f { o - 0x45 } else if o >= 0x51 && o <= 0x5a { o - 0x50 } else { 0 };
        if k == 2 || k >= 7 { c = compare(0, false, c, 0); neg = !neg; continue; }
        break;
    }
    return c, neg;
}
// 1 or 0 if every path to here decided it, else -1.
fn known(c: i64) -> i64 {
    if is_const(c) { return if ins[c].imm != 0 { 1 } else { 0 }; }
    if fact_block[c] != 0 && dominates(fact_block[c]) { return fact_true[c]; }
    return -1;
}

fn pop() -> i64 { return st.pop(); }
fn push(v: i64) { st.push(v as! u32); }

fn flat_count(from: i64, n: i64) -> i64 {
    var k = n;
    for i in n { if tys[from + i] == V128 { k += 1; } }
    return k;
}
fn get_cell(k: i64, ty: i64) -> i64 { return effect(GGET, ty, if ty == I32 { 32 } else { 64 }, 0, 0, 0, cell(k)); }
fn global_get(g: i64) -> i64 {
    var x: i64 = dval[latest[nlocals + g]];
    if x == 0 {
        let ty = globals[g].ty;
        x = effect(GGET, ty, if ty == I32 { 32 } else { 64 }, 0, 0, 0, g);
        set_var(nlocals + g, x);
    }
    return x;
}
fn global_set(g: i64, x: i64) { let _ = effect(GSET, 0, 0, x, 0, 0, g); set_var(nlocals + g, x); }
fn thrown_edge() -> i64 {
    let id = new_edge(cur);
    let t .= tries[tries.len - 1];
    add_edge(id, t.edges, t.tail, t.count);
    return id;
}
// An exception goes to the next try_table around here, or out of the function.
fn raise() {
    if tries.len > 0 { end_block(JMP, 0, thrown_edge(), 0); } else { end_block(UNWIND, 0, 0, 0); blocks[cur].cold = true; }
    alive = false;
}
fn throw(k: i64) {
    let x = types[tags[k].ty];
    for i in x.np { let _ = effect(GSET, 0, 0, st[st.len - x.np + i], 0, 0, cell(tags[k].cell + i)); }
    let _ = effect(GSET, 0, 0, iconst(I32, k), 0, 0, cell(0));
    raise();
}
// Behind the code of a try_table: finds which of its labels an exception goes to.
fn catches(at: i64) {
    let was = p;
    p = at;
    for _ in u() {
        let all = byte() != 0;
        let k = if all { 0 } else { u() };
        let label = u() + 1;
        if !alive { break; }
        if !all && tags.len > 1 {
            let c = compare(1, false, get_cell(0, I32), iconst(I32, k));
            let from = cur;
            let b = new_block(from);
            let taken = edge_to(from, b);
            carry(k); branch(label);
            let next = new_block(from);
            let go = edge_to(from, next);
            cur = from;
            end_block(BR, c, taken, go);
            cur = next; alive = true;
            continue;
        }
        if !all { carry(k); }
        branch(label);
    }
    if alive { raise(); }
    p = was;
}
fn carry(k: i64) {
    let x = types[tags[k].ty];
    for i in x.np { push(get_cell(tags[k].cell + i, tys[x.params + i])); }
}
// A call that is the last thing its function does. The function called takes
// its place, if all arguments fit into registers.
fn tail_call(func: i64, ty: i64) {
    let t = types[ty];
    var ints: i64 = 0; var floats: i64 = 0;
    for i in t.np { let x = tys[t.params + i]; if type_float(x) { floats += 1; } else { ints += if x == V128 { 2 } else { 1 }; } }
    if ints > 7 || floats > 8 || (func >= 0 && func < imports.len) {
        call(func, ty, false); ret(); return;
    }
    let id = call_of(func, ty);
    ins[id].ty = 0; ins[id].bits = TAIL as! u8;
    end_block(RET, 0, 0, 0);
    alive = false;
}
fn call_of(func: i64, ty: i64) -> i64 {
    let t = types[ty];
    let target = if func < 0 { pop() } else { 0 };
    let start = args.len;
    for i in t.np {
        let x = st[st.len - t.np + i];
        if ins[x].ty == V128 { args.push(half(x, 0) as! u32); args.push(half(x, 1) as! u32); } else { args.push(x); }
    }
    st.resize(st.len - t.np, 0);
    let n = args.len - start;
    for i in n { use(args[start + i]); }
    let single = t.nr == 1 && tys[t.results] != V128;
    let id = mk(if func < 0 { CALLI } else { CALL }, if single { tys[t.results] } else { 0 }, if single && tys[t.results] == I32 { 32 } else { 64 },
        target, start, n, if func < 0 { ty } else { func }, cur);
    if func < 0 { use(target); }
    link(id);
    return id;
}
fn call(func: i64, ty: i64, caught: bool) {
    let id = call_of(func, ty);
    let t = types[ty];
    if ins[id].ty != 0 { push(id); }
    else {
        // All of them are taken before one is used: they follow the call.
        let first = ins.len;
        for i in t.nr {
            let r: i64 = tys[t.results + i];
            for _ in if r == V128 { 2 } else { 1 } { let _ = effect(RESULT, if r == V128 { I64 } else { r }, if r == I32 { 32 } else { 64 }, 0, 0, 0, ins.len - first); }
        }
        var k = first;
        for i in t.nr {
            if tys[t.results + i] == V128 { push(both_halves(k, k + 1)); k += 2; } else { push(k); k += 1; }
        }
    }
    cache_mask = 0;
    for g, i in globals { if g.mutable && dval[latest[nlocals + i]] != 0 { set_var(nlocals + i, 0); } }
    if dval[latest[nvars - 1]] != 0 { set_var(nvars - 1, 0); }
    if caught && tries.len > 0 && !(func >= 0 && func < imports.len) {
        let c = effect(THREW, I32, 1, 0, 0, 0, 0);
        let from = cur;
        let thrown = thrown_edge();
        let next = new_block(from);
        let go = edge_to(from, next);
        cur = from;
        end_block(BR, c, thrown, go);
        cur = next;
    }
}
fn ret() {
    let nr = frames[0].nr;
    let start = args.len;
    for i in nr {
        let x = st[st.len - nr + i];
        if ins[x].ty == V128 { args.push(half(x, 0) as! u32); args.push(half(x, 1) as! u32); } else { args.push(x); }
    }
    for i in start..args.len { use(args[i]); }
    end_block(RET, 0, start, args.len - start);
    alive = false;
}
fn branch(n: i64) {
    let f = frames.len - 1 - n;
    if f == 0 { ret(); return; }
    end_block(JMP, 0, label_edge(f, cur), 0);
    alive = false;
}
fn branch_if(n: i64) {
    let c, neg = cond_value(pop());
    let k = known(c);
    if k >= 0 { if (k == 1) != neg { branch(n); } return; }
    let f = frames.len - 1 - n;
    let from = cur;
    if f == 0 {
        // Return from a block of its own.
        let seq = cache_seq; let mask = cache_mask;
        let b = new_block(from);
        let taken = edge_to(from, b);
        ret();
        alive = true;
        let next = new_block(from);
        let go = edge_to(from, next);
        cur = from;
        end_block(BR, c, if neg { go } else { taken }, if neg { taken } else { go });
        cur = next; cache_seq = seq; cache_mask = mask;
        learn(c, neg);
        return;
    }
    let taken = label_edge(f, from);
    let next = new_block(from);
    let go = edge_to(from, next);
    cur = from;
    end_block(BR, c, if neg { go } else { taken }, if neg { taken } else { go });
    cur = next;
    learn(c, neg);
}
fn branch_table() {
    let n = u();
    var targets: u32[>..] = [];
    for _ in n + 1 { targets.push(u() as! u32); }
    let v = pop();
    let from = cur;
    let list = args.len;
    // Room for the edges, because making one adds to the same array.
    for _ in n + 1 { args.push(0); }
    for i in n + 1 {
        let f = frames.len - 1 - targets[i];
        var j: i64 = 0;
        while targets[j] != targets[i] { j += 1; }
        if j < i { args[list + i] = args[list + j]; continue; }
        if f == 0 {
            let b = new_block(from);
            args[list + i] = edge_to(from, b) as! u32;
            ret();
            cur = from;
        } else { args[list + i] = label_edge(f, from) as! u32; }
    }
    cur = from;
    let lo, hi = span(v, 3);
    blocks[cur].within = lo >= 0 && hi <= n; // no need to test the number
    end_block(SWITCH, v, list, n + 1);
    alive = false;
}
fn begin_loop() {
    let no = loop_no;
    loop_no += 1;
    let pre = cur;
    let f = push_frame(F_LOOP);
    frames[f].no = no as! u32;
    let first: i64 = set_start[no];
    // Counters start in front of the loop and go one way from there.
    bounds.clear();
    for i in set_len[no] {
        let how = sets[first + i] >> 28;
        if how != UP && how != DOWN { continue; }
        let v: i64 = sets[first + i] & 0xfffffff;
        if v >= nlocals || var_ty[v] != I64 { continue; }
        let lo, hi = span(get_var(v), 4);
        bounds.push(Bound { variable: v, lo: if how == UP { lo } else { 0 - FAR }, hi: if how == UP { FAR } else { hi } });
    }
    let l = loops.len;
    loops.push(Loop { header: 0, pre: pre as! u32, parent: cur_loop as! u32, depth: loops[cur_loop].depth + 1 });
    let e = new_edge(pre);
    end_block(JMP, 0, e, 0);
    cur_loop = l;
    let h = new_block(pre);
    loops[l].header = h as! u32;
    edges[e].to = h as! u32;
    blocks[h].preds = 1;
    frames[f].loop_id = l as! u32;
    loops[l].writes = (set_flags[no] & 1) != 0;
    if loops[l].writes { cache_mask = 0; }
    var k: i64 = 0;
    for i in set_len[no] {
        let v: i64 = sets[first + i] & 0xfffffff;
        let before = latest[v];
        if v >= nlocals { set_var(v, 0); continue; }
        var lo: i64 = 0 - FAR; var hi: i64 = FAR;
        if k < bounds.len && bounds[k].variable == v { lo = bounds[k].lo; hi = bounds[k].hi; k += 1; }
        lazies.push(Lazy { bb: h as! u32, variable: v as! u32, start: before, done: 0, lo: lo, hi: hi });
        set_var(v, 0);
        dval[latest[v]] = LAZY | ((lazies.len - 1) as! u32);
    }
    if (set_flags[no] & 2) != 0 { for i in nlocals..nvars { set_var(i, 0); } }
    let np: i64 = frames[f].np;
    frames[f].height = (st.len - np) as! u32;
    for i in np {
        let x = st[st.len - np + i];
        if ins[x].op == PAIR { fail("a loop takes a v128 at", p); }
        st[st.len - np + i] = loop_phi(l, -1 - i, tys[frames[f].type_at + i], x) as! u32;
    }
}
fn begin_if() {
    let c, neg = cond_value(pop());
    var k = known(c);
    if k >= 0 && neg { k = 1 - k; }
    if k >= 0 {
        let f = push_frame(if k == 1 { F_IF_TRUE } else { F_IF_FALSE });
        frames[f].height = (st.len - frames[f].np) as! u32;
        frames[f].params = args.len as! u32;
        for i in frames[f].np { args.push(st[(frames[f].height as i64) + i]); }
        if k == 0 { alive = false; }
        return;
    }
    let from = cur;
    let f = push_frame(F_IF);
    frames[f].height = (st.len - frames[f].np) as! u32;
    frames[f].params = args.len as! u32;
    for i in frames[f].np { args.push(st[(frames[f].height as i64) + i]); }
    let then = new_block(from);
    let taken = edge_to(from, then);
    cur = from;
    end_block(BR, c, if neg { 0 } else { taken }, if neg { taken } else { 0 });
    cur = then;
    learn(c, !neg);
}
// The other way out of an `if` goes to e.
fn other_edge(b: i64, e: i64) { if blocks[b].e0 == 0 { blocks[b].e0 = e as! u32; } else { blocks[b].e1 = e as! u32; } }
fn begin_else() {
    let fi = frames.len - 1;
    let was = frames[fi].kind;
    if alive { end_block(JMP, 0, label_edge(fi, cur), 0); }
    st.resize(frames[fi].height, 0);
    if was != F_IF_TRUE { for i in frames[fi].np { st.push(args[(frames[fi].params as i64) + i]); } }
    alive = false;
    frames[fi].kind = F_ELSE as! u8;
    if was == F_IF_TRUE || !frames[fi].alive { return; }
    alive = true;
    let from: i64 = frames[fi].bb;
    rewind(fi, frames[fi].time);
    cache_mask = older(frames[fi].mask, frames[fi].seq);
    if was == F_IF_FALSE { cur = from; return; }
    let b = new_block(from);
    let e = edge_to(from, b);
    other_edge(from, e);
    let c: i64 = blocks[from].cond;
    learn(c, blocks[from].e0 == e);
}
fn end_frame() {
    let fi = frames.len - 1;
    let kind = frames[fi].kind;
    if kind == F_LOOP {
        let l: i64 = frames[fi].loop_id;
        loops[l].closed = true;
        var q: i64 = loops[l].pend;
        while q != 0 { close_phi(l, q); q = pends[q].next; }
        loops[l].last = (blocks.len - 1) as! u32;
        cur_loop = loops[l].parent;
        pop_frame();
        if alive {
            let from = cur;
            let e = new_edge(from);
            end_block(JMP, 0, e, 0);
            let b = new_block(from);
            edges[e].to = b as! u32;
            blocks[b].preds = 1;
        }
        return;
    }
    if kind == F_TRY {
        if alive { end_block(JMP, 0, label_edge(fi, cur), 0); }
        let t = tries.pop();
        let x .= frames[fi];
        let first = x.edges; let count = x.count; let nr = x.nr;
        x.edges = t.edges; x.count = t.count; x.nr = 0;
        join(fi);
        catches(t.catches);
        let y .= frames[fi];
        y.edges = first; y.count = count; y.nr = nr;
        join(fi);
        pop_frame();
        return;
    }
    if kind == F_IF {
        if alive { end_block(JMP, 0, label_edge(fi, cur), 0); }
        // Without `else` the values that came in go on.
        let from: i64 = frames[fi].bb;
        let height: i64 = frames[fi].height;
        st.resize(height, 0);
        for i in frames[fi].np { st.push(args[(frames[fi].params as i64) + i]); }
        let e = label_edge(fi, from);
        edges[e].time = frames[fi].time; edges[e].mask = frames[fi].mask; edges[e].seq = frames[fi].seq;
        other_edge(from, e);
        join(fi);
        pop_frame();
        if frames.len > 0 && blocks[cur].preds == 1 { learn(blocks[from].cond, blocks[from].e0 == e); }
        return;
    }
    if kind == F_IF_FALSE && frames[fi].alive && frames[fi].edges == 0 { alive = true; pop_frame(); return; }
    if kind == F_IF_FALSE && frames[fi].alive { alive = true; cur = frames[fi].bb; }
    if frames[fi].edges == 0 {
        if !alive { st.resize(frames[fi].height, 0); }
        pop_frame();
        return;
    }
    if alive { end_block(JMP, 0, label_edge(fi, cur), 0); }
    join(fi);
    pop_frame();
}
fn skip_dead() {
    var depth: i64 = 0;
    while true {
        let op = byte();
        if op == 0x02 || op == 0x04 || op == 0x1f { depth += 1; }
        else if op == 0x03 { depth += 1; loop_no += 1; }
        else if op == 0x0b { if depth == 0 { p -= 1; return; } depth -= 1; }
        else if op == 0x05 && depth == 0 { p -= 1; return; }
        skip_immediate(op);
    }
}

fn local_get(x: i64) {
    let v: i64 = local_var[x];
    if local_ty[x] == V128 && !whole { push(pair(get_var(v), get_var(v + 1))); } else { push(get_var(v)); }
}
fn local_set(x: i64, value: i64) {
    let v: i64 = local_var[x];
    if local_ty[x] == V128 && !whole { set_var(v, ins[value].a); set_var(v + 1, ins[value].b); } else { set_var(v, value); }
}
fn add_local(ty: i64) {
    local_var.push(var_ty.len as! u32); local_ty.push(ty as! u8);
    if ty == V128 { var_ty.push(I64 as! u8); var_ty.push(I64 as! u8); } else { var_ty.push((if ty == REF { I64 } else { ty }) as! u8); }
}
fn half(v: i64, k: i64) -> i64 {
    if ins[v].op != LOAD16 { return half_of(v, k); }
    // Only that half, if the memory is still the same.
    var m = cache_mask;
    while m != 0 {
        let c = cache[ctz(m as! u64)];
        m &= m - 1;
        if c.op != LOAD16 || c.value != v { continue; }
        let hit = cache_find(c.address, c.offset + k * 8, 0x29);
        if hit != 0 { return hit; }
        let r = effect(0x29, I64, 64, ins[v].a, 0, ins[v].c, ins[v].imm + k * 8);
        cache_put(c.address, c.offset + k * 8, 0x29, r);
        return r;
    }
    return half_of(v, k);
}
fn both_halves(lo: i64, hi: i64) -> i64 { return if whole { joined(lo, hi) } else { pair(lo, hi) }; }
fn memory_lane(op: i64) {
    let code: i64[4] = [0x31, 0x33, 0x35, 0x29]; let into: i64[4] = [0x3c, 0x3d, 0x3e, 0x37];
    let off = memarg();
    if op == 0 {
        let a = pop();
        if whole { push(load(LOAD16, a, off)); } else { let lo = load(0x29, a, off); push(pair(lo, load(0x29, a, off + 8))); }
        return;
    }
    if op == 11 {
        let v = pop(); let a = pop();
        if whole { store(STORE16, a, off, v); } else { store(0x37, a, off, ins[v].a); store(0x37, a, off + 8, ins[v].b); }
        return;
    }
    if op <= 6 { push(extended([0, 135, 137, 167, 169, 199, 201][op], load(0x2b, pop(), off), false)); return; }
    if op <= 10 { let k = op - 7; push(same_lanes(8 << k, load([0x31, 0x33, 0x2a, 0x2b][k], pop(), off))); return; }
    if op >= 92 { push(both_halves(load(code[op - 90], pop(), off), num(0))); return; }
    let k = (op - 84) % 4; let at = byte();
    let v = pop(); let a = pop();
    if op < 88 { push(set_lane(v, 8 << k, at, load(code[k], a, off))); }
    else { store(into[k], a, off, if k == 3 { half(v, at) } else { get_lane(v, I32, 8 << k, at) }); }
}
fn vector() {
    let op = u();
    if op <= 11 || (op >= 84 && op <= 93) { memory_lane(op); return; }
    if op == 12 { let lo = fixed(8); let hi = fixed(8); push(if whole { wide(lo, hi) } else { pair(num(lo), num(hi)) }); return; }
    if op == 13 { let lo = fixed(8); let hi = fixed(8); let b = pop(); push(shuffled(pop(), b, lo, hi)); return; }
    // An index of 16 or more gets its highest bit set.
    if op == 14 { let which = lane(code(112), pop(), every(8, 0x70)); push(lane(0x20100, pop(), which)); return; }
    let ty, bits = lane_type(min(op, 34));
    if op <= 20 { let x = pop(); push(if whole { same_lanes(bits, x) } else { pair(x, x) }); return; }
    if op <= 34 {
        let at = byte();
        if replaces(op) {
            let x = pop(); let v = pop();
            push(if whole { set_lane(v, bits, at, x) } else if at == 0 { pair(x, ins[v].b) } else { pair(ins[v].a, x) });
            return;
        }
        let v = pop();
        let y = if ty == I64 { half(v, at) } else { get_lane(v, ty, bits, at) };
        push(if op == 21 || op == 24 { convert(if bits == 8 { 0xc0 } else { 0xc1 }, y) } else { y });
        return;
    }
    let kind: i64 = KINDS[op];
    if op == 82 { let c = pop(); let b = pop(); push(choice(pop(), b, c)); return; }
    if kind == 'h' {
        let k = (op - 107) / 32; let how = (op - 107) % 32;
        let n = convert(0xad, arith(10, false, pop(), iconst(I32, (8 << k) - 1)));
        push(if k == 0 { shift_bytes(how, pop(), n) } else { shift(k, how, pop(), n) });
        return;
    }
    let b: i64 = if kind == 'b' { pop() } else { 0 };
    let a = pop();
    if op == 83 { push(compare(2, false, high_bits(simple(35, a, none()), 8), iconst(I32, 0xffff))); return; }
    if kind == 't' {
        let k = (op - 99) / 32;
        // Either whether no lane is 0, or the highest bits.
        push(if ((op - 99) & 31) == 0 { compare(0, false, high_bits(simple([35, 45, 55, 214][k], a, none()), 8), 0) } else { high_bits(a, 8 << k) });
        return;
    }
    if op >= 135 && op <= 202 && ((op - 135) & 31) < 4 { push(extended(op, a, (op & 1) == 0)); return; }
    if op >= 156 && op <= 223 && ((op - 156) & 31) < 4 {
        let upper = (op & 1) != 0;
        let x = extended(op - 21, a, upper); let y = extended(op - 21, b, upper);
        push(if op < 160 { simple(149, x, y) } else if op < 192 { simple(181, x, y) } else if op < 222 { lane(0x20128, x, y) } else { times32(x, y) });
        return;
    }
    push(simple(op, a, b));
}
fn misc() {
    let op = u();
    if op <= 7 {
        let a = pop();
        push(gvn_find(0xe0 + op, if op < 4 { I32 } else { I64 }, if op < 4 { 32 } else { 64 }, a, 0, 0, 0));
        return;
    }
    if op == 9 { let _ = effect(GSET, 0, 0, iconst(I32, 0), 0, 0, cell(segment_cell + u())); return; }
    if op == 8 || op == 10 || op == 11 {
        let segment = if op == 8 { u() } else { 0 };
        let to = u(); let from = if op == 10 { u() } else { 0 };
        let n = pop(); let s = pop(); let d = pop();
        if to + from > 0 {
            let all = unsigned(n);
            let source = if op == 10 { view_part(from, s, all) } else { s };
            let _ = effect(if op == 10 { COPY } else { FILL }, 0, 0, view_part(to, d, all), source, all, 1);
            cache_mask = 0;
            return;
        }
        check_address(d);
        if op == 10 { check_address(s); }
        check_address(n);
        let _ = effect(if op == 8 { INIT } else if op == 10 { COPY } else { FILL }, 0, 0, d, s, n, segment);
        cache_mask = 0;
        return;
    }
    fail("unsupported instruction 0xfc", op);
}

fn build(func: i64) {
    let t = types[funcs[func]];
    let b = bodies[func - imports.len];
    p = b.start;
    ins.clear(); twos.clear(); twos.push(0); twos.push(0); uses.clear(); blocks.clear(); edges.clear(); loops.clear(); phi_ops.clear(); args.clear(); doms.clear();
    fact_block.clear(); fact_true.clear(); fact_of.clear(); facts.clear(); facts.push(Fact { bb: 0, next: 0, lo: 0, hi: 0 });
    st.clear(); local_var.clear(); local_ty.clear(); var_ty.clear();
    latest.clear(); dval.clear(); back_to.clear(); lazies.clear(); pends.clear();
    gvn_gen += 1; cur = 0; cur_loop = 0; tries.clear(); loop_no = 0; frame_ids = 0; cache_mask = 0; cache_seq = 0; cache_next = 0;
    let _ = mk(0, 0, 0, 0, 0, 0, 0, 0);
    doms.push(0);
    blocks.push(Block {}); // the entry holds the parameters
    edges.push(Edge { from: 0, time: 0, args: 0, mask: 0, seq: 0 });
    loops.push(Loop { header: 0, pre: 0, parent: 0, depth: 0 });
    pends.push(Pend { phi: 0, variable: 0, start: 0, next: 0 });
    for i in t.np { add_local(strict[t.params + i]); }
    let np = var_ty.len;
    for _ in u() {
        let n = u(); let ty = val_type(byte());
        if local_ty.len + n > 50000 { fail("too many locals at", p); }
        for _ in n { add_local(ty); }
    }
    nlocals = var_ty.len;
    nvars = nlocals + globals.len + 1;
    scan(t, b.end);
    for v in nvars { latest.push(v as! u32); back_to.push(Back { prev: 0, far: v as! u32, depth: 0 }); }
    for v in nlocals {
        if v < np {
            let ty: i64 = var_ty[v];
            let x = effect(PARAM, ty, if ty == I32 { 32 } else { 64 }, 0, 0, 0, v);
            dval.push(x as! u32);
        } else { dval.push(iconst(var_ty[v], 0) as! u32); }
    }
    if whole {
        for ty, i in local_ty {
            if ty != V128 { continue; }
            let v: i64 = local_var[i];
            var_ty[v] = V128 as! u8;
            dval[v] = joined(dval[v], dval[v + 1]) as! u32;
        }
    }
    for g in globals {
        if !g.mutable && g.ty != V128 { dval.push(iconst(g.ty, g.value) as! u32); } else { dval.push(0); }
    }
    dval.push(0);
    listed.clear(); listed.resize(nvars, 0); touches.clear(); frames.clear();
    alive = true;
    frame_ids = 1;
    frames.push(Frame { kind: 0, height: 0, bb: 0, results: t.results as! u32, nr: t.nr as! u32, time: 0, touched: 0, id: 1, mask: 0, seq: 0, alive: true });
    while frames.len > 0 {
        if !alive { skip_dead(); }
        let op = byte();
        if op == 0x20 { local_get(u()); }
        else if op == 0x21 { local_set(u(), pop()); }
        else if op == 0x22 { local_set(u(), st[st.len - 1]); }
        else if op == 0x41 { push(iconst(I32, sleb(32))); }
        else if op == 0x42 { push(iconst(I64, sleb(64))); }
        else if op >= 0x28 && op <= 0x35 { let off = memarg(); push(load(op, pop(), off)); }
        else if op >= 0x36 && op <= 0x3e { let off = memarg(); let v = pop(); store(op, pop(), off, v); }
        else if op >= 0x45 && op <= 0x5a {
            let wide = op >= 0x50;
            let k = op - (if wide { 0x50 } else { 0x45 });
            if k == 0 { push(compare(0, wide, pop(), 0)); } else { let y = pop(); let x = pop(); push(compare(k, wide, x, y)); }
        }
        else if op >= 0x67 && op <= 0x8a {
            let wide = op >= 0x79;
            let k = op - (if wide { 0x79 } else { 0x67 });
            if k <= 2 { push(arith(k, wide, pop(), 0)); } else {
                let y = pop(); let x = pop();
                // Division traps, so it stays where it is.
                if k >= 6 && k <= 9 && !(is_const(y) && (if wide { ins[y].imm } else { sext32(ins[y].imm) }) > 0) {
                    let kk = if ins[x].bits < (if wide { 64 } else { 32 }) && ins[y].bits < (if wide { 64 } else { 32 }) { k | 1 } else { k };
                    let bits = if kk == 7 { ins[x].bits as i64 } else if kk == 9 { min(ins[x].bits as i64, ins[y].bits as i64) } else if wide { 64 } else { 32 };
                    push(effect(op - k + kk, if wide { I64 } else { I32 }, bits, x, y, 0, 0));
                } else {
                    let whole = if k == 11 { join_bytes(x, y, wide) } else { 0 };
                    push(if whole != 0 { whole } else { arith(k, wide, x, y) });
                }
            }
        }
        else if op == 0x04 { begin_if(); }
        else if op == 0x05 { begin_else(); }
        else if op == 0x0b { if frames.len == 1 { if alive { ret(); } frames.pop_n(1); } else { end_frame(); } }
        else if op == 0x02 { let f = push_frame(F_BLOCK); frames[f].height = (st.len - frames[f].np) as! u32; }
        else if op == 0x03 { begin_loop(); }
        else if op == 0x0c { branch(u()); }
        else if op == 0x0d { branch_if(u()); }
        else if op == 0x0e { branch_table(); }
        else if op == 0x0f { ret(); }
        else if op == 0x10 { let f = u(); call(f, funcs[f], true); }
        else if op == 0x11 { let ty = u(); skip_leb(); call(-1, ty, true); }
        else if op == 0x12 { let f = u(); tail_call(f, funcs[f]); }
        else if op == 0x13 { let ty = u(); skip_leb(); tail_call(-1, ty); }
        else if op == 0x08 { throw(u()); }
        else if op == 0x1f {
            let f = push_frame(F_TRY); frames[f].height = (st.len - frames[f].np) as! u32;
            tries.push(Try { frame: f, catches: p });
            for _ in u() { if byte() == 0 { skip_leb(); } skip_leb(); }
        }
        else if op == 0x23 {
            let g: i64 = global_at[u()];
            push(if globals[g].wide { both_halves(global_get(g), global_get(g + 1)) } else { global_get(g) });
        }
        else if op == 0x24 {
            let g: i64 = global_at[u()]; let x = pop();
            if globals[g].wide { global_set(g, half(x, 0)); global_set(g + 1, half(x, 1)); } else { global_set(g, x); }
        }
        else if op == 0x25 || op == 0x26 {
            let t = lists[u()];
            let v = if op == 0x26 { pop() } else { 0 }; let i = pop();
            var x: i64 = 0;
            if is_const(i) && ins[i].imm < t.size {
                if op == 0x25 { x = get_cell(t.cell + ins[i].imm, I64); }
                else { let _ = effect(GSET, 0, 0, v, 0, 0, cell(t.cell + ins[i].imm)); }
            }
            else { x = effect(if op == 0x25 { TGET } else { TSET }, I64, 64, i, v, 0, cell(t.cell) | (t.size << 32)); }
            if op == 0x25 { push(x); }
        }
        else if op == 0xd0 { skip_leb(); push(iconst(I64, 0)); }
        else if op == 0xd1 { push(compare(0, true, pop(), 0)); }
        else if op == 0x3f {
            let k = u();
            push(if k > 0 { convert(0xa7, arith(15, true, view(k, 1), num(16))) } else { memory_size() });
        }
        else if op == 0x40 {
            skip_leb();
            push(effect(MEMGROW, if mem64 { I64 } else { I32 }, if mem64 { 64 } else { 32 }, pop(), 0, 0, 0));
            set_var(nvars - 1, 0);
        }
        else if op == 0x00 { end_block(TRAP, 0, 0, 0); blocks[cur].cold = true; alive = false; }
        else if op == 0x01 {}
        else if op == 0x1a { let _ = pop(); }
        else if op == 0x1b || op == 0x1c {
            if op == 0x1c { for _ in u() { byte(); } }
            let c = pop(); let y = pop(); let x = pop();
            push(select_of(c, x, y));
        }
        else if op == 0x43 { push(iconst(F32, fixed(4))); }
        else if op == 0x44 { push(iconst(F64, fixed(8))); }
        else if op >= 0x5b && op <= 0x66 { let y = pop(); let x = pop(); push(gvn_find(op, I32, 1, x, y, 0, 0)); }
        else if op >= 0x8b && op <= 0xa6 {
            let ty = if op < 0x99 { F32 } else { F64 };
            let k = op - (if op < 0x99 { 0x8b } else { 0x99 });
            if k <= 6 { push(gvn_find(op, ty, 64, pop(), 0, 0, 0)); } else { let y = pop(); let x = pop(); push(gvn_find(op, ty, 64, x, y, 0, 0)); }
        }
        else if (op >= 0xa8 && op <= 0xab) || (op >= 0xae && op <= 0xb1) {
            // These trap on numbers that don't fit.
            let ty = if op <= 0xab { I32 } else { I64 };
            push(effect(op, ty, if ty == I32 { 32 } else { 64 }, pop(), 0, 0, 0));
        }
        else if op >= 0xa7 && op <= 0xc4 { push(convert(op, pop())); }
        else if op == 0xfc { misc(); }
        else if op == 0xfd { vector(); }
        else { fail("unsupported instruction", op); }
    }
}
