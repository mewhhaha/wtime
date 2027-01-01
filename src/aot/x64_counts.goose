namespace waot;

import std;
import os;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_ssa;
import aot.x64_ssa_emit;
import aot.x64_dce;
import aot.pgo;

// Execution counts for --optimize. A program built with --count-blocks PATH
// maps the file at PATH, which the compiler made, and adds one to a counter in
// it whenever it enters a block. --block-counts PATH reads such a file. Each
// instruction then carries the count of its block in `aux` while bodies are
// inlined and rewritten, on a scale that turns factors into sums.
//
// The file has a page with "WTCOUNT1", a hash of the module and the number of
// instructions, followed by a u32 for each decoded instruction, of which the
// first one of each block is used.

const COUNT_BASE: i64 = 0x60000000; // where the program maps the file
const COUNT_HEADER: i64 = 4096;
const COUNT_NONE: u8 = 0;           // not known
const COUNT_ZERO: u8 = 2;           // 1 has a meaning for some instructions
const COUNT_ONE: i64 = 3;           // one execution, twice as many is COUNT_STEPS more
const COUNT_STEPS: i64 = 6;
const COUNT_RARE: f64 = 67108864.0; // a block is rare if that many others ran for each time it did

var x64_count_path: u8[>..] = [];   // of a program that counts
var x64_count_size: i64 = 0;        // instructions of the module
var x64_counts: u32[>..] = [];      // by decoded instruction
var x64_count_total: f64 = 0.0;     // their sum
var x64_entry_count: f64 = 0.0;     // of the function that is compiled, or 0 if it did not run

fn counts_header(raw: const u8[:], instructions: i64, out: u8[>..]&) {
    out.append("WTCOUNT1");
    binary::write_u64le(out, pgo_hash(raw));
    binary::write_u64le(out, instructions as! u64);
}

// Makes the file that a counting program writes to.
fn make_counts(raw: const u8[:], instructions: i64) -> bool {
    var data: u8[>..] = [];
    counts_header(raw, instructions, data);
    data.resize(COUNT_HEADER + instructions * 4, 0);
    return write_file(x64_count_path, data);
}

// Whether the file belongs to this module.
fn read_counts(path: const u8[:], raw: const u8[:], instructions: i64) -> bool {
    var data: u8[>..] = [];
    var header: u8[>..] = [];
    counts_header(raw, instructions, header);
    if !read_file(path, data) || data.len != COUNT_HEADER + instructions * 4 || data[..header.len] != header { return false; }
    x64_counts.clear();
    x64_count_total = 0.0;
    for i in 0..instructions {
        x64_counts.push(binary::u32le(data, COUNT_HEADER + i * 4));
        x64_count_total += x64_counts[i] as f64;
    }
    return true;
}

// 2^(1/2), 2^(1/4) and so on.
const COUNT_ROOTS: f64[16] = [1.4142135623730951, 1.189207115002721, 1.0905077326652577, 1.0442737824274138, 1.0218971486541166, 1.0108892860517005, 1.0054299011128027, 1.0027112750502025, 1.0013547198921082, 1.0006771306930664, 1.0003385080526823, 1.0001692397053021, 1.0000846162726944, 1.0000423072413958, 1.0000211533969647, 1.0000105766425498];

fn count_log2(x: f64) -> f64 {
    var n = 0.0;
    var rest = x;
    while rest >= 2.0 { rest = rest * 0.5; n += 1.0; }
    var part = 0.5;
    for root in COUNT_ROOTS {
        if rest >= root { rest = rest / root; n += part; }
        part = part * 0.5;
    }
    return n;
}

fn count_exp2(x: f64) -> f64 {
    var r = 1.0;
    var rest = x;
    while rest >= 1.0 { rest -= 1.0; r = r * 2.0; }
    var part = 0.5;
    for root in COUNT_ROOTS {
        if rest >= part { rest -= part; r = r * root; }
        part = part * 0.5;
    }
    return r;
}

// The levels of an instruction with another 8 binary digits, which `fine` has.
fn count_level(n: f64) -> i64 {
    if n <= 0.0 { return (COUNT_ZERO as i64) << 8; }
    return min((COUNT_ONE << 8) + (count_log2(max(n, 1.0)) * ((COUNT_STEPS << 8) as f64) + 0.5) as! i64, 0xFFFF);
}

// The number of executions that such a level stands for.
fn count_times(level: i64) -> f64 {
    if level < COUNT_ONE << 8 { return 0.0; }
    return count_exp2(((level - (COUNT_ONE << 8)) as f64) / ((COUNT_STEPS << 8) as f64));
}

inline fn count_of(ins: const wdec::Instruction&) -> i64 { return (ins.aux as i64) << 8 | ins.fine as i64; }
fn count_give(ins: wdec::Instruction&, level: i64) { ins.aux = (level >> 8) as! u8; ins.fine = (level & 255) as! u8; }

// The number of executions that the level in aux stands for.
fn count_value(level: u8) -> f64 { return count_times((level as i64) << 8); }

// Whether an instruction can carry a count. Some use `aux` themselves.
fn count_takes(op: u16) -> bool { return op < 0xD0 && op != 0x1A && op != 0x1B && op != 0x1C && op != 0x1F; }

// A function can have a graph even when the register generator cannot
// compile it. Use exactly the same block boundaries for writing and
// reading counts, including in the stack generator.
fn count_graph(s: Ssa&, m: const wdec::Module&, bi: i64) -> bool {
    s.blocks.clear(); s.ranges.clear(); s.frames.clear(); s.table_pool.clear();
    s.body = bi;
    s.results = m.subtypes[m.functions[bi]].len2;
    return ssa_graph(s, m);
}

fn x64_count_heads(s: Ssa&, m: const wdec::Module&, bi: i64, heads: bool[>..]&) {
    heads.clear();
    if !count_graph(s, m, bi) { return; }
    let body = m.bodies[bi];
    heads.resize(body.insns_len, false);
    for b in s.blocks {
        if b.first < 0 { continue; }
        let at = s.ranges[b.first].from - body.insns_start;
        if at < heads.len { heads[at] = true; }
    }
}

// Lets calls to functions with the same code, such as instances of a generic function, go to the first of them, which
// gets the counts of all. The passes after this give code that ran differently other shapes, which would keep them apart.
fn count_together(m: wdec::Module&) {
    var live: u8[>..] = [];
    var canon: i32[>..] = [];
    for _ in 0..8 {
        x64_compute_canon_decoded(m, live, canon);
        var changed = false;
        for ins, i in m.insns {
            if ins.opcode != 0x10 && ins.opcode != 0x12 || ins.a < m.imported_funcs { continue; }
            let bi = (ins.a - m.imported_funcs) as i64;
            if canon[bi] as i64 != bi { m.insns[i].a = (canon[bi] as! u32) + m.imported_funcs; changed = true; }
        }
        if !changed { break; }
    }
    for bi in 0..m.bodies.len {
        let c = canon[bi] as i64;
        if c == bi { continue; }
        for k in 0..m.bodies[bi].insns_len {
            let sum = (x64_counts[m.bodies[c].insns_start + k] as u64) + (x64_counts[m.bodies[bi].insns_start + k] as u64);
            x64_counts[m.bodies[c].insns_start + k] = min(sum, 0xFFFFFFFF) as! u32;
        }
    }
    for bi in 0..m.bodies.len {
        let c = canon[bi] as i64;
        if c == bi { continue; }
        for k in 0..m.bodies[bi].insns_len { x64_counts[m.bodies[bi].insns_start + k] = x64_counts[m.bodies[c].insns_start + k]; }
    }
}

// Gives the instructions of a decoded module, before any change, the counts of their blocks.
fn apply_counts(m: wdec::Module&) {
    count_together(m);
    var s = Ssa {};
    for bi in 0..m.bodies.len {
        if !count_graph(s, m, bi) { continue; }
        let end = m.bodies[bi].insns_start + m.bodies[bi].insns_len;
        for b in 0..s.blocks.len {
            let r = s.blocks[b].first;
            if r < 0 { continue; }
            let level = count_level(x64_counts[s.ranges[r].from] as f64);
            for ip in s.ranges[r].from..min(s.ranges[r].to + 1, end) { if count_takes(m.insns[ip].opcode) { count_give(m.insns[ip], level); } }
        }
    }
}

// The level of code that is entered at its start and runs to its end, or 0 if nothing tells. The passes over Wasm code
// move instructions, which keep the count of the place they come from, so most of the code decides.
fn count_most(m: const wdec::Module&, from: i64, to: i64) -> i64 {
    var levels: i64[8] = [0; 8];
    var votes: i64[8] = [0; 8];
    var n: i64 = 0;
    for ip in from..to {
        if !count_takes(m.insns[ip].opcode) || m.insns[ip].aux == COUNT_NONE { continue; }
        let level = count_of(m.insns[ip]);
        var k: i64 = 0;
        while k < n && levels[k] != level { k += 1; }
        if k == 8 { continue; }
        if k == n { levels[n] = level; n += 1; }
        votes[k] += 1;
    }
    var best: i64 = 0;
    for k in 1..n { if votes[k] >= votes[best] { best = k; } }
    return if n == 0 { 0 } else { levels[best] };
}

// The level of a function: that of its code up to the first branch or loop.
fn count_entry(m: const wdec::Module&, from: i64, to: i64) -> i64 {
    var end = from;
    while end < to {
        let op = m.insns[end].opcode;
        end += 1;
        if op >= 0x03 && op <= 0x0F && op != 0x0B { break; }
    }
    let level = count_most(m, from, end);
    return if level > 0 { level } else { count_most(m, from, to) };
}
fn count_first(m: const wdec::Module&, from: i64, to: i64) -> u8 { return (count_entry(m, from, to) >> 8) as! u8; }

// About how many instructions of a function ran.
fn count_ran(m: const wdec::Module&, from: i64, to: i64) -> f64 {
    var level: i64 = 0;
    var times = 0.0;
    var ran = 0.0;
    for ip in from..to {
        let ins = m.insns[ip];
        if count_takes(ins.opcode) && ins.aux != COUNT_NONE && count_of(ins) != level {
            level = count_of(ins);
            times = count_times(level);
        }
        ran = ran + times;
    }
    return ran;
}

// Gives code from a function entered `entry` times its count where that is entered `site` times.
fn count_scale(ins: wdec::Instruction&, entry: i64, site: i64) {
    let level = count_of(ins);
    if ins.aux <= COUNT_ZERO || entry >> 8 <= COUNT_ZERO as i64 || site >> 8 == COUNT_NONE as i64 { return; }
    let zero = (COUNT_ZERO as i64) << 8;
    if site >> 8 == COUNT_ZERO as i64 { count_give(ins, zero); return; }
    let x = level + site - entry;
    count_give(ins, if x < COUNT_ONE << 8 { zero } else { min(x, 0xFFFF) });
}

// What is left of n after m. The digits of a count end at about a thousandth.
inline fn count_left(n: f64, m: f64) -> f64 { return if n - m < n * 0.002 { 0.0 } else { n - m }; }

struct SsaFlow { from: i64 = 0, to: i64 = 0, k: i64 = 0, n: f64 = -1.0 }

// Finds how often each block ran and which way its branch went, in the graph as the program has it. What goes into a
// block comes out of it, which tells about the blocks without instructions and about the edges.
fn ssa_weigh(s: Ssa&, m: const wdec::Module&) {
    x64_entry_count = 0.0;
    if x64_counts.len == 0 || x64_count_path.len > 0 { return; }
    let body = m.bodies[s.body];
    let end = body.insns_start + body.insns_len;
    let entry = count_times(count_entry(m, body.insns_start, end));
    if entry == 0.0 { return; }
    x64_entry_count = entry;
    ssa_order(s, false);
    var flows: SsaFlow[>..] = [];
    for b in s.order {
        var level: i64 = 0;
        var r = s.blocks[b].first;
        while r >= 0 && level == 0 {
            level = count_most(m, s.ranges[r].from, min(s.ranges[r].to + 1, end));
            r = s.ranges[r].next;
        }
        s.blocks[b].count = if b == 0 { entry } else if level == 0 { -1.0 } else { count_times(level) };
        let n = ssa_succ_count(s, b);
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            var again = false;
            if s.blocks[b].term == SO_TABLE { for j in 0..k { if ssa_succ(s, b, j) == t { again = true; break; } } }
            if !again { flows.push(SsaFlow { from: b, to: t, k: k, .. }); }
        }
    }
    // For each block the sum of what is known of its ways in and out, and the number of the others.
    var into: f64[>..] = [];
    var out: f64[>..] = [];
    var into_open: i64[>..] = [];
    var out_open: i64[>..] = [];
    into.resize(s.blocks.len, 0.0);
    out.resize(s.blocks.len, 0.0);
    into_open.resize(s.blocks.len, 0);
    out_open.resize(s.blocks.len, 0);
    for f in flows { out_open[f.from] += 1; into_open[f.to] += 1; }
    var open = flows.len;
    var guess = false;
    for _ in 0..200 {
        if open == 0 { break; }
        var found = false;
        for f, i in flows {
            if f.n >= 0.0 { continue; }
            let p = f.from;
            let t = f.to;
            if s.blocks[p].count < 0.0 && into_open[p] == 0 { s.blocks[p].count = into[p]; }
            if s.blocks[t].count < 0.0 && out_open[t] == 0 && s.blocks[t].term != SO_RET && s.blocks[t].term != SO_TRAP { s.blocks[t].count = out[t]; }
            var n = -1.0;
            if s.blocks[p].count >= 0.0 && (out_open[p] == 1 || out[p] >= s.blocks[p].count * 0.998) { n = count_left(s.blocks[p].count, out[p]); }
            else if s.blocks[t].count >= 0.0 && t != 0 && (into_open[t] == 1 || into[t] >= s.blocks[t].count * 0.998) { n = count_left(s.blocks[t].count, into[t]); }
            else if guess {
                // Several answers fit. Share what is left by what the targets have room for.
                let rest = if s.blocks[p].count >= 0.0 { max(s.blocks[p].count - out[p], 0.0) / (out_open[p] as f64) } else { 0.0 };
                let room = if s.blocks[t].count >= 0.0 { max(s.blocks[t].count - into[t], 0.0) } else { rest };
                n = min(rest, room);
                guess = false;
            }
            if n < 0.0 { continue; }
            flows[i].n = n;
            out[p] += n;
            into[t] += n;
            out_open[p] -= 1;
            into_open[t] -= 1;
            open -= 1;
            found = true;
        }
        if !found { guess = true; }
    }
    for b in s.order { if s.blocks[b].count < 0.0 { s.blocks[b].count = max(into[b], out[b]); } }
    for f in flows {
        if f.k != 0 || s.blocks[f.from].term != SO_BRANCH { continue; }
        let all = s.blocks[f.from].count;
        let n = if f.n >= 0.0 { f.n } else { all * 0.5 };
        // Both sides are known where the other one was found first.
        s.blocks[f.from].share = if out[f.from] > 0.0 { min(n / out[f.from], 1.0) } else { 0.5 };
    }
}

// Replaces the estimated frequencies of blocks by the counted ones, if the function ran.
fn ssa_counted(s: Ssa&, m: const wdec::Module&) {
    if x64_entry_count == 0.0 { return; }
    for b in s.order { s.blocks[b].freq = max(s.blocks[b].count / x64_entry_count, 0.00001); }
}

// Lets the program map its counters, or go on without if it cannot.
fn x64_map_counts(a: X64Asm&) {
    if x64_count_path.len == 0 { return; }
    var name: u8[>..] = [];
    name.append(x64_count_path);
    name.push(0);
    let size = COUNT_HEADER + (x64_count_size + 1023) / 1024 * 4096;
    x64_lea_rip(a, RDI, 2, x64_add_rodata(a, name));
    x64_mov_ri32(a, RSI, 2);        // O_RDWR
    x64_xor_rr(a, false, RDX, RDX);
    x64_mov_ri32(a, RAX, 2);        // open
    x64_syscall(a);
    x64_mov_rr(a, true, R8, RAX);
    x64_mov_ri32(a, R10, 0x11);     // MAP_SHARED | MAP_FIXED
    let opened = x64_new_label(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_GE, opened);
    x64_mov_ri32(a, R10, 0x32);     // MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS
    x64_bind(a, opened);
    x64_mov_ri32(a, RDI, COUNT_BASE as! u32);
    x64_mov_ri32(a, RSI, size as! u32);
    x64_mov_ri32(a, RDX, 3);
    x64_xor_rr(a, false, R9, R9);
    x64_mov_ri32(a, RAX, 9);        // mmap
    x64_syscall(a);
}

// lock inc dword [counter of the block]: processes share the file.
fn x64_count_block(a: X64Asm&, ip: i64) {
    let at = (COUNT_BASE + COUNT_HEADER + ip * 4) as! u32;
    a.code.append([0xF0 as u8, 0xFF, 0x04, 0x25, at as! u8, (at >> 8) as! u8, (at >> 16) as! u8, (at >> 24) as! u8]);
}

struct SsaLink { freq: f64 = 0.0, from: i64 = 0, to: i64 = 0 }
struct SsaChain { first: i64 = 0, freq: f64 = 0.0 }

// Orders the code of the blocks by their counts, so that the more frequent
// ways between them need no jump. The registers are assigned by then, and moves
// belong to edges, so any order will do that starts with the entry. In the
// result, block + blocks is the entry of a block for jumps from code without a
// frame, and block + 2 * blocks its copy of a return for them. Returns how many
// stand before the rare ones, which ssa_bodies puts behind all functions.
fn ssa_chain(s: const Ssa&, layout: i64[>..]&) -> i64 {
    // A block below this frequency is rare.
    let least = if x64_entry_count > 0.0 { min(x64_count_total / COUNT_RARE / x64_entry_count, 0.01) } else { 0.0 };
    // The entries of blocks for jumps from code without a frame, and the returns for it, have their own places.
    let n = s.blocks.len;
    let blocks = layout.len;
    var freq: f64[>..] = [];
    for b in s.blocks { freq.push(b.freq); }
    freq.resize(3 * n, 0.0);
    for i in 0..blocks {
        let b = layout[i];
        if s.blocks[b].entry >= 0 { layout.push(n + b); }
        if s.blocks[b].bare_ret >= 0 { layout.push(2 * n + b); }
    }
    if layout.len < 3 && least == 0.0 { return layout.len; }
    var next: i64[>..] = [];
    var prev: i64[>..] = [];
    var top: i64[>..] = [];    // the first block of a chain, found through its members
    next.resize(3 * n, -1);
    prev.resize(3 * n, -1);
    for b in 0..3 * n { top.push(b); }
    var links: SsaLink[>..] = [];
    for i in 0..blocks {
        let b = layout[i];
        let x = s.blocks[b];
        let ways = ssa_succ_count(s, b);
        // An empty block between two others has the frequency of its edge.
        var sum = 0.0;
        for k in 0..ways { sum += s.blocks[ssa_succ(s, b, k)].freq; }
        for k in 0..ways {
            var t = ssa_target(s, ssa_succ(s, b, k));
            if t < 0 { continue; }
            let f = if ways == 1 { x.freq } else if sum > 0.0 { s.blocks[ssa_succ(s, b, k)].freq * x.freq / sum } else { 0.5 * x.freq };
            if x.bare && s.blocks[t].bare_ret >= 0 { t += 2 * n; freq[t] += f; }
            // A plain jump makes the frame before it.
            else if x.bare && s.blocks[t].entry >= 0 && x.term != SO_JUMP { t += n; freq[t] += f; }
            if x.term == SO_JUMP || x.term == SO_BRANCH { links.push(SsaLink { freq: f, from: b, to: t }); }
        }
    }
    for i in blocks..layout.len { if layout[i] < 2 * n { links.push(SsaLink { freq: freq[layout[i]], from: layout[i], to: layout[i] - n }); } }
    sort(links) { x, y => x.freq > y.freq || x.freq == y.freq && x.from < y.from }
    for l in links {
        if l.to == layout[0] || next[l.from] >= 0 || prev[l.to] >= 0 { continue; }
        if least > 0.0 && (freq[l.from] < least) != (freq[l.to] < least) { continue; }
        var a = l.from;
        while top[a] != a { top[a] = top[top[a]]; a = top[a]; }
        if a == l.to { continue; }
        next[l.from] = l.to;
        prev[l.to] = l.from;
        top[l.to] = a;
    }
    var chains: SsaChain[>..] = [];
    for b in layout {
        if prev[b] >= 0 { continue; }
        var most = 0.0;
        var k = b;
        while k >= 0 { most = max(most, freq[k]); k = next[k]; }
        chains.push(SsaChain { first: b, freq: if b == layout[0] { 1.0e300 } else { most } });
    }
    // Chains that run less often go later, so that code that runs together shares cache lines.
    let bounds: f64[5] = [0.4, 0.1, 0.02, 0.002, 0.0];
    layout.clear();
    var usual: i64 = 0;
    for round in 0..5 {
        for c in chains {
            if c.freq < least { continue; }
            if c.freq < bounds[round] || round > 0 && c.freq >= bounds[round - 1] { continue; }
            var k = c.first;
            while k >= 0 { layout.push(k); k = next[k]; }
        }
    }
    usual = layout.len;
    for c in chains {
        if c.freq >= least { continue; }
        var k = c.first;
        while k >= 0 { layout.push(k); k = next[k]; }
    }
    return usual;
}
