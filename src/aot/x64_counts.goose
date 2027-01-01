namespace waot;

import std;
import os;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_ssa;
import aot.x64_ssa_emit;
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

var x64_count_path: u8[>..] = [];   // of a program that counts
var x64_count_size: i64 = 0;        // instructions of the module
var x64_counts: u32[>..] = [];      // by decoded instruction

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
    for i in 0..instructions { x64_counts.push(binary::u32le(data, COUNT_HEADER + i * 4)); }
    return true;
}

fn count_level(n: u32) -> u8 {
    if n == 0 { return COUNT_ZERO; }
    // The table has 2^(k/6) in 1/64.
    let steps: u64[6] = [64, 72, 81, 91, 102, 114];
    let whole = 63 - clz(n as u64);
    let part = ((n as u64) << 6) >> (whole as u32);
    var k: i64 = 5;
    while steps[k] > part { k -= 1; }
    return (COUNT_ONE + whole * COUNT_STEPS + k) as! u8;
}

// The number of executions that a level stands for.
fn count_value(level: u8) -> f64 {
    if level <= COUNT_ZERO { return 0.0; }
    let steps: f64[6] = [1.0, 1.122462, 1.259921, 1.414214, 1.587401, 1.781797];
    let n = (level as i64) - COUNT_ONE;
    var x = steps[n % COUNT_STEPS];
    for _ in 0..n / COUNT_STEPS { x = x * 2.0; }
    return x;
}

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

// Gives the instructions of a decoded module, before any change, the counts of their blocks.
fn apply_counts(m: wdec::Module&) {
    var s = Ssa {};
    for bi in 0..m.bodies.len {
        if !count_graph(s, m, bi) { continue; }
        let end = m.bodies[bi].insns_start + m.bodies[bi].insns_len;
        for b in 0..s.blocks.len {
            let r = s.blocks[b].first;
            if r < 0 { continue; }
            let level = count_level(x64_counts[s.ranges[r].from]);
            for ip in s.ranges[r].from..min(s.ranges[r].to + 1, end) { if count_takes(m.insns[ip].opcode) { m.insns[ip].aux = level; } }
        }
    }
}

// The level of the first instruction with one.
fn count_first(m: const wdec::Module&, from: i64, to: i64) -> u8 {
    for ip in from..to { if count_takes(m.insns[ip].opcode) && m.insns[ip].aux != COUNT_NONE { return m.insns[ip].aux; } }
    return COUNT_NONE;
}

// The level of code from a function entered `entry` times where it is entered `site` times.
fn count_scaled(level: u8, entry: u8, site: u8) -> u8 {
    if level <= COUNT_ZERO || entry <= COUNT_ZERO || site == COUNT_NONE { return level; }
    if site == COUNT_ZERO { return COUNT_ZERO; }
    let x = (level as i64) + (site as i64) - (entry as i64);
    return if x < COUNT_ONE { COUNT_ZERO } else { min(x, 255) as! u8 };
}

// Replaces the estimated frequencies of blocks by the counted ones, if the function ran.
fn ssa_counted(s: Ssa&, m: const wdec::Module&) {
    if x64_counts.len == 0 { return; }
    let body = m.bodies[s.body];
    let end = body.insns_start + body.insns_len;
    let entry = count_value(count_first(m, body.insns_start, end));
    if entry == 0.0 { return; }
    for b in s.order {
        var level = COUNT_NONE;
        var r = s.blocks[b].first;
        while r >= 0 && level == COUNT_NONE {
            level = count_first(m, s.ranges[r].from, min(s.ranges[r].to + 1, end));
            r = s.ranges[r].next;
        }
        s.blocks[b].freq = if level == COUNT_NONE { -1.0 } else { count_value(level) / entry };
    }
    // Blocks without an instruction of the program follow from the ones around them.
    for b in s.order {
        if s.blocks[b].freq >= 0.0 { continue; }
        var f = 0.0;
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            var x = max(s.blocks[p].freq, 0.0);
            if s.blocks[p].term == SO_BRANCH {
                let o = if s.blocks[p].s0 == b { s.blocks[p].s1 } else { s.blocks[p].s0 };
                if o != b && s.blocks[o].preds == 1 && s.blocks[o].freq >= 0.0 { x = max(x - s.blocks[o].freq, 0.0); }
            }
            f += x;
        }
        if s.blocks[b].term == SO_JUMP && s.blocks[s.blocks[b].s0].freq >= 0.0 { f = min(f, s.blocks[s.blocks[b].s0].freq); }
        s.blocks[b].freq = f;
    }
    // After jump threading, a merge block can keep its pre-threading count even
    // though predecessors bypassed it. Bound non-header blocks by incoming flow.
    for b in s.order {
        if b == 0 || s.blocks[b].body_len > 0 { continue; }
        var bound = 0.0;
        var acyclic = true;
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            if s.blocks[p].rpo < 0 { continue; }
            if s.blocks[p].rpo >= s.blocks[b].rpo { acyclic = false; break; }
            bound += max(s.blocks[p].freq, 0.0);
        }
        if acyclic && s.blocks[b].freq > bound { s.blocks[b].freq = bound; }
    }
    for b in s.order { s.blocks[b].freq = max(s.blocks[b].freq, 0.00001); }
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
// belong to edges, so any order will do that starts with the entry.
fn ssa_chain(s: const Ssa&, layout: i64[>..]&) {
    if layout.len < 3 { return; }
    var next: i64[>..] = [];
    var prev: i64[>..] = [];
    var top: i64[>..] = [];    // the first block of a chain, found through its members
    next.resize(s.blocks.len, -1);
    prev.resize(s.blocks.len, -1);
    for b in 0..s.blocks.len { top.push(b); }
    var links: SsaLink[>..] = [];
    for b in layout {
        let x = s.blocks[b];
        if x.term == SO_JUMP {
            let t = ssa_target(s, x.s0);
            if t >= 0 { links.push(SsaLink { freq: x.freq, from: b, to: t }); }
        } else if x.term == SO_BRANCH {
            let f = s.blocks[x.s0].freq;
            let g = s.blocks[x.s1].freq;
            // An empty block between two others has the frequency of its edge.
            let share = if f + g > 0.0 { x.freq / (f + g) } else { 0.5 };
            let t = ssa_target(s, x.s0);
            let u = ssa_target(s, x.s1);
            if t >= 0 { links.push(SsaLink { freq: f * share, from: b, to: t }); }
            if u >= 0 { links.push(SsaLink { freq: g * share, from: b, to: u }); }
        }
    }
    sort(links) { x, y => x.freq > y.freq || x.freq == y.freq && x.from < y.from }
    for l in links {
        if l.to == layout[0] || next[l.from] >= 0 || prev[l.to] >= 0 { continue; }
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
        while k >= 0 { most = max(most, s.blocks[k].freq); k = next[k]; }
        chains.push(SsaChain { first: b, freq: if b == layout[0] { 1.0e300 } else { most } });
    }
    // Chains that run less often go later, so that code that runs together shares cache lines.
    let bounds: f64[5] = [0.4, 0.1, 0.02, 0.002, 0.0];
    layout.clear();
    for round in 0..5 {
        for c in chains {
            if c.freq < bounds[round] || round > 0 && c.freq >= bounds[round - 1] { continue; }
            var k = c.first;
            while k >= 0 { layout.push(k); k = next[k]; }
        }
    }
}
