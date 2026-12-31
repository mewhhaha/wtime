// The parts of an executable around the compiled functions: small routines in
// machine code, the way into the runtime, and the file itself. The file's
// segments are the program's first state, so nothing is copied at the start.
import std;
import asm;
import wasm;
import ir;
import alloc;
import emit;

const CODE_BASE: i64 = 0x400000;
const HEADERS: i64 = 1472; // the ELF header and at most 25 segments
const STACK: i64 = (1 << 44) + (1 << 40);
const STACK_SIZE: i64 = 1 << 26;
const FN_CAP: i64 = 1 << 20;
// Processes share the whole pages of an array, so its first page isn't used.
const SHARED: i64 = 1024;

struct Segment { address: i64, start: i64, len: i64, size: i64, flags: i64 }
var segments: Segment[>..] = [];
var fn_at: u32[FN_CAP] = [0; FN_CAP]; // where a function is in the file
var rt_at: i64[4] = [0; 4];

fn back(c: i64, to: i64) {
    if at + 2 - to > 128 { fail("a short jump is too long"); }
    e((if c < 0 { 0xeb } else { 0x70 | c }) as! u64, 1); e(((to - at - 1) as! u64) & 255, 1);
}
fn call_at(to: i64) { e(0xe8, 1); e32(to - at - 4); }
fn lea_at(r: i64) -> i64 { head(1, 0x8d, r, 0, 0); e((((r & 7) << 3) | 5) as! u64, 1); e(0, 4); return at; }
fn point(from: i64, to: i64) { patch32(from - 4, to - from); }
fn ld(r: i64, base: i64, disp: i64) { m_at(base, disp); rm(1, 0x8b, r); }
fn alu(k: i64, d: i64, s: i64) { rr(1, (k << 3) | 3, d, s); }
fn wide(load: bool, r: i64) { vrm(1, 6, 0, if load { 0x6f } else { 0x7f }, r, 0); } // ymm, any address
fn narrow(load: bool, r: i64) { vrm(1, 2, 0, if load { 0x6f } else { 0x7f }, r, 0); } // xmm

fn grow_stub() {
    // Pages in RAX. Returns the old size, or -1 of the size of an address.
    let failed: i64 = if mem64 { -1 } else { 0xffffffff };
    for r in [7, 6, 2, 8, 9, 10, 11] { push_r(r); }
    ld(RDX, R15, MEMORY_SIZE);
    mov_ri(RCX, mem_max); alu(5, RCX, RDX);
    alu(7, RAX, RCX);
    let some = short(BE);
    mov_ri(RAX, failed);
    let end = short(-1);
    land(some);
    rr(1, 0x85, RAX, RAX);
    let none = short(Z);
    push_r(RAX); push_r(RDX);
    mov_rr(1, RDI, RDX); rr(1, 0xc1, 4, RDI); e(mem_shift as! u64, 1); alu(0, RDI, R15);
    mov_rr(1, RSI, RAX); rr(1, 0xc1, 4, RSI); e(mem_shift as! u64, 1);
    mov_ri(RDX, 3); mov_ri(R10, 0x104022); mov_ri(R8, -1); mov_ri(R9, 0); mov_ri(RAX, 9);
    syscall();
    pop_r(RDX); pop_r(RCX);
    rr(1, 0x85, RAX, RAX);
    let ok = short(9);
    mov_ri(RAX, failed);
    let end2 = short(-1);
    land(ok);
    m_at(R15, MEMORY_SIZE); rm(1, 0x01, RCX);
    land(none);
    mov_rr(1, RAX, RDX);
    land(end); land(end2);
    for r in [11, 10, 9, 8, 2, 6, 7] { pop_r(r); }
    e(0xc3, 1);
}
fn block_start() {
    push_r(RDI); push_r(RSI); push_r(RDX);
    ld(RDI, RSP, 32); ld(RCX, RSP, 48);
    in_memory(RDI);
}
// The RCX bytes at the address in r are in memory. Makes r a real address.
fn in_memory(r: i64) {
    ld(RAX, R15, MEMORY_SIZE); rr(1, 0xc1, 4, RAX); e(mem_shift as! u64, 1);
    alu(5, RAX, r);
    let past = short(B);
    alu(7, RAX, RCX);
    let ok = short(AE);
    land(past); e(0xf4, 1);
    land(ok);
    alu(0, r, R15);
}
fn block_end() { pop_r(RDX); pop_r(RSI); pop_r(RDI); e(0xc3, 1); }
fn size_below(n: i64) -> i64 { alu_ri(1, 7, RCX, n); return short(B); }
// Sizes from n to 2n by two parts that may overlap, for the sizes of most
// blocks. An address that is outside of the memory faults by itself.
fn part(n: i64, r: i64, write: bool) {
    if n == 32 { wide(!write, r); } else if n == 16 { narrow(!write, r); }
    else if n == 8 { if write { vrm(1, 1, 0, 0xd6, r, 0); } else { vrm(1, 2, 0, 0x7e, r, 0); } }
    else { vrm(1, 1, 0, if write { 0x7e } else { 0x6e }, r, 0); }
}
fn small_blocks(copy: bool) {
    ld(RCX, RSP, 24);
    alu_ri(1, 7, RCX, 64);
    e(0x870f, 2); e(0, 4);
    let large = at;
    if !copy { m_at(RSP, 16); vrm(1, 1, 0, 0x6e, 14, 0); vrr(2, 5, 0, 0x78, 14, 0, 14); }
    for n in [32, 16, 8, 4] {
        let less = size_below(n);
        if copy {
            ld(RAX, RSP, 16); alu(0, RAX, R15);
            m_at(RAX, 0); part(n, 14, false); m_idx(RAX, RCX, 0, 0 - n); part(n, 15, false);
        }
        ld(RAX, RSP, 8); alu(0, RAX, R15);
        m_at(RAX, 0); part(n, 14, true); m_idx(RAX, RCX, 0, 0 - n); part(n, if copy { 15 } else { 14 }, true);
        e(0xc3, 1);
        land(less);
    }
    patch32(large - 4, at - large);
}
fn copy_stub() {
    small_blocks(true);
    block_start();
    ld(RSI, RSP, 40); in_memory(RSI);
    var small = size_below(32);
    mov_rr(1, RAX, RDI); alu(5, RAX, RSI); alu(7, RAX, RCX);
    let backward = short(B);
    alu_ri(1, 7, RCX, 2048);
    let huge = short(AE);
    // The last 32 bytes are read before anything is written.
    m_idx(RSI, RCX, 0, -32); wide(true, 14);
    m_idx(RDI, RCX, 0, -32); rm(1, 0x8d, RDX);
    var again = at;
    m_at(RSI, 0); wide(true, 15); m_at(RDI, 0); wide(false, 15);
    alu_ri(1, 0, RSI, 32); alu_ri(1, 0, RDI, 32); alu_ri(1, 5, RCX, 32); alu_ri(1, 7, RCX, 32);
    back(A, again);
    m_at(RDX, 0); wide(false, 14);
    block_end();
    land(huge); e(0xa4f3, 2); block_end();
    land(backward);
    m_at(RSI, 0); wide(true, 14);
    again = at;
    m_idx(RSI, RCX, 0, -32); wide(true, 15); m_idx(RDI, RCX, 0, -32); wide(false, 15);
    alu_ri(1, 5, RCX, 32); alu_ri(1, 7, RCX, 32);
    back(A, again);
    m_at(RDI, 0); wide(false, 14);
    block_end();
    land(small);
    small = size_below(16);
    m_at(RSI, 0); narrow(true, 14); m_idx(RSI, RCX, 0, -16); narrow(true, 15);
    m_at(RDI, 0); narrow(false, 14); m_idx(RDI, RCX, 0, -16); narrow(false, 15);
    block_end();
    for n in [8, 4, 2] {
        land(small);
        small = size_below(n);
        let w: i64 = if n == 8 { 1 } else { 0 };
        let word: i64 = if n == 2 { P66 } else { 0 };
        m_at(RSI, 0); rm(w, 0x8b | word, RAX); m_idx(RSI, RCX, 0, 0 - n); rm(w, 0x8b | word, RDX);
        m_at(RDI, 0); rm(w, 0x89 | word, RAX); m_idx(RDI, RCX, 0, 0 - n); rm(w, 0x89 | word, RDX);
        block_end();
    }
    land(small);
    rr(1, 0x85, RCX, RCX);
    let none = short(Z);
    m_at(RSI, 0); rm(0, 0x1b6, RAX); m_at(RDI, 0); rm(0, 0x88, RAX);
    land(none);
    block_end();
}
fn fill_stub() {
    small_blocks(false);
    block_start();
    m_at(RSP, 40); rm(0, 0x1b6, RAX);
    mov_ri(RDX, 0x0101010101010101); rr(1, 0xaf | E0F, RAX, RDX);
    var small = size_below(32);
    alu_ri(1, 7, RCX, 1024);
    let huge = short(AE);
    vrr(1, 1, 1, 0x6e, 15, 0, RAX); vrr(2, 5, 0, 0x59, 15, 0, 15);
    m_idx(RDI, RCX, 0, -32); wide(false, 15);
    let again = at;
    m_at(RDI, 0); wide(false, 15);
    alu_ri(1, 0, RDI, 32); alu_ri(1, 5, RCX, 32); alu_ri(1, 7, RCX, 32);
    back(A, again);
    block_end();
    land(huge);
    alu_ri(1, 7, RCX, 1 << 20); e(0x830f, 2); e(0, 4);
    let slow = at;
    e(0xaaf3, 2); block_end();
    land(small);
    small = size_below(16);
    m_at(RDI, 0); rm(1, 0x89, RAX); m_at(RDI, 8); rm(1, 0x89, RAX);
    m_idx(RDI, RCX, 0, -16); rm(1, 0x89, RAX); m_idx(RDI, RCX, 0, -8); rm(1, 0x89, RAX);
    block_end();
    for n in [8, 4, 2] {
        land(small);
        small = size_below(n);
        let w: i64 = if n == 8 { 1 } else { 0 };
        let word: i64 = if n == 2 { P66 } else { 0 };
        m_at(RDI, 0); rm(w, 0x89 | word, RAX); m_idx(RDI, RCX, 0, 0 - n); rm(w, 0x89 | word, RAX);
        block_end();
    }
    land(small);
    rr(1, 0x85, RCX, RCX);
    let none = short(Z);
    m_at(RDI, 0); rm(0, 0x88, RAX);
    land(none);
    block_end();
    patch32(slow - 4, at - slow);
    // A large part that becomes zero gets fresh pages from Linux, which cost
    // nothing until they are used. That happens for every large array.
    rr(1, 0x85, RAX, RAX); e(0x850f, 2); e32(slow - at - 4);
    m_at(R15, SHARING); alu_mi(1, 7, 0); e(0x850f, 2); e32(slow - at - 4);
    for r in [8, 9, 10, 11] { push_r(r); }
    mov_rr(1, RDX, RDI); alu(0, RDX, RCX); push_r(RDX);
    // up to the first page
    mov_rr(1, RCX, RDI); rr(1, 0xf7, 3, RCX); alu_ri(1, 4, RCX, 4095); e(0xaaf3, 2);
    ld(RSI, RSP, 0); alu(5, RSI, RDI); alu_ri(1, 4, RSI, -4096); push_r(RSI); push_r(RDI);
    mov_ri(RDX, 3); mov_ri(R10, 0x4032); mov_ri(R8, -1); mov_ri(R9, 0); mov_ri(RAX, 9);
    syscall();
    pop_r(RDI); pop_r(RSI);
    pop_r(RCX);
    // what is left: everything if Linux refused, else the last part of a page
    rr(1, 0x85, RAX, RAX); let refused = short(8);
    alu(0, RDI, RSI);
    land(refused);
    alu(5, RCX, RDI); mov_ri(RAX, 0); e(0xaaf3, 2);
    for r in [11, 10, 9, 8] { pop_r(r); }
    block_end();
}
var table_at: i64 = 0;
fn table_stub() {
    // Index in RAX, type in RCX. The entries are filled in at the end.
    push_r(RDX);
    alu_ri(1, 7, RAX, table.len);
    let inside = short(B);
    let wrong = at;
    e(0xcc, 1);
    land(inside);
    let from = lea_at(RDX);
    m_idx(RDX, RAX, 3, 4); rm(0, 0x3b, RCX);
    back(NZ, wrong);
    m_idx(RDX, RAX, 3, 0); rm(1, 0x63, RAX);
    alu(0, RAX, RDX);
    pop_r(RDX);
    e(0xc3, 1);
    while (at & 7) != 0 { e(0xcc, 1); }
    table_at = at;
    point(from, at);
    for _ in table { e32(0); e32(-1); }
}
fn stubs() {
    for i in 4 {
        while (at & 15) != 0 { e(0xcc, 1); }
        rt_at[i] = at;
        if i == RT_GROW { grow_stub(); } else if i == RT_COPY { copy_stub(); }
        else if i == RT_FILL { fill_stub(); } else { table_stub(); }
    }
}

// What the runtime itself is made of. Arguments arrive like in any function.
fn primitive(name: const u8[:]) -> bool {
    if name == "sys" {
        mov_rr(1, RAX, RDI); mov_rr(1, RDI, RSI); mov_rr(1, RSI, RDX); mov_rr(1, RDX, R8);
        mov_rr(1, R8, R10); mov_rr(1, R10, R9); mov_rr(1, R9, R11);
        syscall();
        mov_rr(1, RDI, RAX);
    }
    else if name == "here" { alu(0, RDI, R15); }
    else if name == "own_base" { mov_rr(1, RDI, R15); }
    else if name == "get" { ld(RDI, RDI, 0); }
    else if name == "put" { m_at(RDI, 0); rm(1, 0x89, RSI); }
    else if name == "get8" { m_at(RDI, 0); rm(0, 0x1b6, RDI); }
    else if name == "move" { mov_rr(1, RCX, RDX); e(0xa4f3, 2); }
    else if name == "cas" { mov_rr(0, RAX, RSI); e(0xf0, 1); m_at(RDI, 0); rm(0, 0xb1 | E0F, RDX); mov_rr(0, RDI, RAX); }
    else if name == "call_guest" {
        push_r(R15); mov_ri(R15, BASE); mov_rr(1, RAX, RDI); mov_rr(1, RDI, RSI); mov_rr(1, RSI, RDX);
        rr(0, 0xff, 2, RAX); pop_r(R15);
    }
    else { return false; }
    e(0xc3, 1);
    return true;
}

// The compiled runtime: lengths, exported names, segments, code.
var blob: u8[>..] = [];
var blob_code: i64 = 0; // where it is in the file
fn word(x: i64) { for i in 8 { blob.push((x >> (i * 8)) as! u8); } }
fn read_word(from: const u8[:], pos: i64&) -> i64 {
    var v: i64 = 0;
    for i in 8 { v |= (from[pos + i] as i64) << (i * 8); }
    pos += 8;
    return v;
}
fn write_runtime() {
    word(at - HEADERS); word(exports.len);
    for x in exports {
        word(x.name_len); blob.append(src[x.name..x.name + x.name_len]);
        word(if x.kind == 0 { fn_at[SHARED + x.index] - HEADERS } else { 0 });
    }
    let code_end = at;
    image(HOST_BASE);
    word(segments.len);
    for s in segments { word(s.address); word(s.size); word(s.len); blob.append(out[s.start..s.start + s.len]); }
    blob.append(out[HEADERS..code_end]);
}
struct Entry { name: i64, len: i64, at: i64 }
var entries: Entry[>..] = [];
var entry_names: u8[>..] = [];
fn read_runtime(from: const u8[:]) {
    var q: i64 = 0;
    let code_len = read_word(from, q);
    let n = read_word(from, q);
    blob_code = at;
    for _ in n {
        let k = read_word(from, q);
        let name = entry_names.len;
        entry_names.append(from[q..q + k]);
        q += k;
        entries.push(Entry { name: name, len: k, at: blob_code + read_word(from, q) });
    }
    let start = from.len - code_len;
    copy_from(out[at..at + code_len], from[start..]);
    at += code_len;
}
fn runtime_segments(from: const u8[:]) {
    var q: i64 = 8;
    for _ in read_word(from, q) { let k = read_word(from, q); q += k + 8; }
    for _ in read_word(from, q) {
        let address = read_word(from, q); let size = read_word(from, q); let len = read_word(from, q);
        let start = file_place(address);
        copy_from(out[start..start + len], from[q..q + len]);
        at = start + len;
        q += len;
        segments.push(Segment { address: address, start: start, len: len, size: size, flags: 6 });
    }
}
fn entry(name: const u8[:]) -> i64 {
    for x in entries { if entry_names[x.name..x.name + x.len] == name { return x.at; } }
    return -1;
}

fn import_stubs(own: bool) {
    for m, i in imports {
        while (at & 7) != 0 { e(0xcc, 1); }
        fn_at[SHARED + i] = at as! u32;
        let name = src[m.name..m.name + m.name_len];
        if own && primitive(name) { continue; }
        var full: u8[>..] = [];
        full.append(src[m.mod..m.mod + m.mod_len]);
        full.push('_');
        full.append(name);
        if own {
            let f = find_export(if full == "goose_abort" { "own_abort" } else { full[..] }, 0);
            if f < 0 { fail(full); }
            call_to(f);
        } else {
            let to = entry(full);
            if to < 0 { full.append(" is not supported as an import"); fail(full); }
            push_r(R15); mov_ri(R15, HOST_BASE); call_at(to); pop_r(R15);
        }
        e(0xc3, 1);
    }
}
fn start_stub() -> i64 {
    // The signal handler gets its arguments from Linux.
    let handler = at;
    ld(RSI, RSI, 16); mov_ri(R15, HOST_BASE); call_at(entry("trap"));
    let restorer = at;
    mov_ri(RAX, 15); syscall();
    let start = at;
    mov_rr(1, RAX, RSP);
    mov_ri(RSP, STACK + STACK_SIZE);
    push_r(RAX);
    mov_ri(R15, HOST_BASE);
    call_at(entry("_start"));
    pop_r(RDI);
    point(lea_at(RSI), handler); point(lea_at(RDX), restorer);
    let reserve = find_export("goose.reserve", 0);
    if reserve >= 0 {
        let _ = lea_at(R8);
        rel[rel_at] = (at - 4) as! u32; rel[rel_at + 1] = reserve as! u32; rel_at += 2;
    }
    mov_ri(R9, STACK);
    call_at(entry("begin"));
    mov_ri(R15, BASE);
    if start_fn >= 0 { call_to(start_fn); }
    let main = find_export("_start", 0);
    if main >= 0 && main != start_fn { call_to(main); }
    mov_ri(R15, HOST_BASE);
    mov_ri(RDI, 0);
    call_at(entry("goose_exit"));
    return start;
}

fn file_place(address: i64) -> i64 {
    let to = at + ((address - at) & 4095);
    for i in at..to { out[i] = 0; } // moved code may be left here
    return to;
}
// The globals and the filled parts of the memory.
fn image(base: i64) {
    let below = 16 + globals.len * 8;
    var from = base - below;
    at = file_place(from);
    segments.push(Segment { address: from, start: at, len: below, size: below, flags: 6 });
    for i in globals.len {
        let g = globals[globals.len - 1 - i];
        if g.func { fail("a global is a function"); }
        e(g.value as! u64, 8);
    }
    e(0, 8); e(mem_min as! u64, 8);
    var gap: i64 = 4096;
    while true {
        var n: i64 = 0; var end: i64 = 0;
        for d in datas {
            if d.dest < end { fail("data segments overlap or are out of order"); }
            if d.dest - end >= gap { n += 1; }
            end = d.dest + d.len;
        }
        if end > (mem_min << mem_shift) { fail("a data segment is outside of the memory"); }
        if n < 12 { break; }
        gap *= 2;
    }
    var end: i64 = 0; // of the data so far, in memory
    for d in datas {
        if d.dest - end >= gap {
            // The part before gets zeros up to this page.
            let s .= segments[segments.len - 1];
            s.size = ((base + d.dest) & -4096) - s.address;
            at = file_place(base + d.dest);
            segments.push(Segment { address: base + d.dest, start: at, len: 0, size: 0, flags: 6 });
        } else {
            for _ in d.dest - end { out[at] = 0; at += 1; }
        }
        copy_from(out[at..at + d.len], src[d.start..d.start + d.len]);
        at += d.len;
        end = d.dest + d.len;
        let s .= segments[segments.len - 1];
        s.len = at - s.start;
        s.size = s.len;
    }
    let s .= segments[segments.len - 1];
    s.size = base + (mem_min << mem_shift) - s.address;
}

// The headers, now that all the sizes are known.
fn write_headers(start: i64, code_end: i64) {
    let end = at;
    at = 0;
    e(0x00010102464c457f, 8); e(0, 8);
    e(0x3e0002, 4); e32(1);
    e((CODE_BASE + start) as! u64, 8); e(64, 8); e(0, 8);
    e32(0); e(0x380040, 4); e((segments.len + 4) as! u64, 2); e(0, 6);
    segment(5, 0, CODE_BASE, code_end, code_end);
    for s in segments { segment(s.flags, s.start, s.address, s.len, s.size); }
    segment(6, 0, STACK - 81920, 0, 65536);
    segment(6, 0, STACK, 0, STACK_SIZE);
    e32(0x6474e551); e32(6); for _ in 5 { e(0, 8); } e(16, 8);
    if at > HEADERS { fail("too many segments"); }
    at = end;
}
fn segment(flags: i64, start: i64, address: i64, len: i64, size: i64) {
    e32(1); e32(flags);
    e(start as! u64, 8); e(address as! u64, 8); e(address as! u64, 8);
    e(len as! u64, 8); e(size as! u64, 8); e(4096, 8);
}
