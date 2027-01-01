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
var rt_at: i64[7] = [0; 7];
let RUNTIME = embed_file("host.bin");

fn back(c: i64, to: i64) {
    if at + 2 - to > 128 { fail("a short jump is too long"); }
    e((if c < 0 { 0xeb } else { 0x70 | c }) as! u64, 1); e(((to - at - 1) as! u64) & 255, 1);
}
fn call_at(to: i64) { e(0xe8, 1); e32(to - at - 4); }
fn point(from: i64, to: i64) { patch32(from - 4, to - from); }
fn ld(r: i64, base: i64, disp: i64) { m_at(base, disp); rm(1, 0x8b, r); }
fn alu(k: i64, d: i64, s: i64) { rr(1, (k << 3) | 3, d, s); }
fn wide(load: bool, r: i64) { vrm(1, 6, 0, if load { 0x6f } else { 0x7f }, r, 0); } // ymm, any address
fn narrow(load: bool, r: i64) { vrm(1, 2, 0, if load { 0x6f } else { 0x7f }, r, 0); } // xmm

fn grow_stub() {
    // Pages in RAX. Returns the old size, or -1 of the size of an address.
    let failed: i64 = if mem64 { -1 } else { 0xffffffff };
    for r in [7, 6, 2, 8, 9, 10, 11] { push_r(r); }
    ld(RDX, ctx, MEMORY_SIZE);
    if library { ld(RCX, ctx, GROWS); } else { mov_ri(RCX, mem_max); }
    alu(5, RCX, RDX);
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
    mov_ri(RDX, 3); mov_ri(R10, if library { 0x4032 } else { 0x104022 }); mov_ri(R8, -1); mov_ri(R9, 0); mov_ri(RAX, 9);
    syscall();
    pop_r(RDX); pop_r(RCX);
    rr(1, 0x85, RAX, RAX);
    let ok = short(9);
    mov_ri(RAX, failed);
    let end2 = short(-1);
    land(ok);
    m_at(ctx, MEMORY_SIZE); rm(1, 0x01, RCX);
    land(none);
    mov_rr(1, RAX, RDX);
    land(end); land(end2);
    for r in [11, 10, 9, 8, 2, 6, 7] { pop_r(r); }
    e(0xc3, 1);
}
// The RCX bytes at the address in r are in memory. Makes r a real address.
fn in_memory(r: i64) {
    ld(RAX, ctx, MEMORY_SIZE); rr(1, 0xc1, 4, RAX); e(mem_shift as! u64, 1);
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
// Jumps of any length.
fn far(cc: i64) -> i64 { e((0x800f | (cc << 8)) as! u64, 2); e(0, 4); return at; }
fn land_far(from: i64) { patch32(from - 4, at - from); }
// n bytes at the address made by m_at or m_idx.
fn part(n: i64, r: i64, write: bool) {
    if n == 32 { wide(!write, r); } else if n == 16 { narrow(!write, r); }
    else if n == 8 { if write { vrm(1, 1, 0, 0xd6, r, 0); } else { vrm(1, 2, 0, 0x7e, r, 0); } }
    else if n == 4 { vrm(1, 1, 0, if write { 0x7e } else { 0x6e }, r, 0); }
    else if write { vrm(3, 1, 0, if n == 2 { 0x15 } else { 0x14 }, r, 0); e(0, 1); }
    else { vrm(if n == 2 { 1 } else { 3 }, 1, 0, if n == 2 { 0xc4 } else { 0x20 }, r, r); e(0, 1); }
}
// Blocks of n to 2n bytes by two parts that may overlap.
fn two_parts(n: i64, copy: bool) {
    if copy { m_at(RAX, 0); part(n, 14, false); m_idx(RAX, RCX, 0, 0 - n); part(n, 15, false); }
    ld(RAX, RSP, -8);
    // The start last: what reads the first fields next then finds them in one write.
    m_idx(RAX, RCX, 0, 0 - n); part(n, if copy { 15 } else { 14 }, true); m_at(RAX, 0); part(n, 14, true);
    e(0xc3, 1);
}
// The source or byte is in RAX, the size in RCX and the destination just below
// the return address. No register but those changes. Up to 64 bytes, an address
// that is outside of the memory faults by itself.
fn block_stub(copy: bool, inside: bool = true, checked: bool = true) {
    if !copy { rr(0, 0x1b6, RAX, RAX); vrr(1, 1, 0, 0x6e, 14, 0, RAX); vrr(2, 5, 0, 0x78, 14, 0, 14); }
    alu_ri(1, 7, RCX, 16);
    let more = far(A);
    for n in [8, 4, 2] { let less = size_below(n); two_parts(n, copy); land(less); }
    rr(1, 0x85, RCX, RCX);
    let none = far(Z);
    two_parts(1, copy);
    land_far(more);
    alu_ri(1, 7, RCX, 64);
    let large = far(A);
    let less = size_below(32);
    two_parts(32, copy);
    land(less);
    two_parts(16, copy);
    land_far(large); land_far(none);
    m_at(RSP, -8); part(8, 15, false);
    push_r(RDI); push_r(RSI); push_r(RDX);
    vrr(1, 1, 1, 0x7e, 15, 0, RDI);
    mov_rr(1, RSI, RAX);
    if checked { alu(5, RDI, R15); in_memory(RDI); }
    if copy && inside { alu(5, RSI, R15); in_memory(RSI); }
    rr(1, 0x85, RCX, RCX);
    let some = short(NZ);
    block_end();
    land(some);
}
fn copy_stub(inside: bool, checked: bool = true) {
    block_stub(true, inside, checked);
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
}
fn fill_stub(checked: bool = true) {
    block_stub(false, true, checked);
    mov_rr(1, RAX, RSI);
    mov_ri(RDX, 0x0101010101010101); rr(1, 0xaf | E0F, RAX, RDX);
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
    alu_ri(1, 7, RCX, 1 << 20);
    let slow = far(AE);
    e(0xaaf3, 2); block_end();
    land_far(slow);
    // A large part that becomes zero gets fresh pages from Linux, which cost
    // nothing until they are used. That happens for every large array.
    rr(1, 0x85, RAX, RAX); e(0x850f, 2); e32(slow - at - 4);
    m_at(ctx, SHARING); alu_mi(1, 7, 0); e(0x850f, 2); e32(slow - at - 4);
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
    // The byte behind tells the handler which fault it is.
    e(0x06cc, 2);
    let wrong = at;
    e(0x07cc, 2);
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
    for d in passive {
        segment_at.push(at);
        copy_from(out[at..at + d.len], src[d.start..d.start + d.len]);
        at += d.len;
    }
    for i in rt_at.len {
        if (i == RT_INIT && passive.len == 0) || (i > RT_INIT && views.len == 0) { continue; }
        while (at & 15) != 0 { e(0xcc, 1); }
        rt_at[i] = at;
        if i == RT_GROW { grow_stub(); } else if i == RT_COPY { copy_stub(true); }
        else if i == RT_FILL { fill_stub(); } else if i == RT_INIT { copy_stub(false); }
        else if i == RT_COPY_RAW { copy_stub(false, false); } else if i == RT_FILL_RAW { fill_stub(false); } else { table_stub(); }
    }
}

fn host_failure() { e(0x08cc, 2); }
// What the runtime itself is made of. Arguments arrive like in any function.
fn primitive(name: const u8[:]) -> bool {
    if name == "sys" || name == "host_syscall" {
        mov_rr(1, RAX, RDI); mov_rr(1, RDI, RSI); mov_rr(1, RSI, RDX); mov_rr(1, RDX, R8);
        mov_rr(1, R8, R10); mov_rr(1, R10, R9); mov_rr(1, R9, R11);
        syscall();
        mov_rr(1, RDI, RAX);
    }
    else if name == "here" { alu(0, RDI, R15); }
    else if name == "own_base" { mov_rr(1, RDI, R15); }
    else if name == "get" || name == "host_load64" { ld(RDI, RDI, 0); }
    else if name == "put" || name == "host_store64" { m_at(RDI, 0); rm(1, 0x89, RSI); }
    else if name == "get8" { m_at(RDI, 0); rm(0, 0x1b6, RDI); }
    else if name == "store8" { m_at(RDI, 0); rm(0, 0x88 | BYTE, RSI); }
    else if name == "store32" { m_at(RDI, 0); rm(0, 0x89, RSI); }
    else if name == "call_code" { mov_rr(1, RAX, RDI); mov_rr(1, RDI, RSI); mov_rr(1, RSI, RDX); mov_rr(1, RDX, R8); rr(0, 0xff, 2, RAX); }
    else if name == "move" || name == "host_copy" { mov_rr(1, RCX, RDX); e(0xa4f3, 2); }
    else if name == "cas" || name == "host_cas32" { mov_rr(0, RAX, RSI); e(0xf0, 1); m_at(RDI, 0); rm(0, 0xb1 | E0F, RDX); mov_rr(0, RDI, RAX); }
    else if name == "call_guest" {
        push_r(R15); mov_ri(R15, BASE); mov_rr(1, RAX, RDI); mov_rr(1, RDI, RSI); mov_rr(1, RSI, RDX);
        rr(0, 0xff, 2, RAX); pop_r(R15);
    }
    else if name == "host_address" { alu(0, RDI, R15); }
    else if name == "guest_address" { mov_ri(RAX, BASE); alu(0, RDI, RAX); }
    else if name == "guest_check" {
        mov_ri(RAX, BASE + MEMORY_SIZE); ld(RAX, RAX, 0); rr(1, 0xc1, 4, RAX); e(16, 1);
        alu(5, RAX, RDI);
        let past = short(B);
        alu(7, RAX, RSI);
        let ok = short(AE);
        land(past); host_failure();
        land(ok);
    }
    else if name == "host_load32" { m_at(RDI, 0); rm(0, 0x8b, RDI); }
    else if name == "host_store32" { m_at(RDI, 0); rm(0, 0x89, RSI); }
    else if name == "host_swap32" { m_at(RDI, 0); rm(0, 0x87, RSI); mov_rr(0, RDI, RSI); }
    else if name == "host_add32" { e(0xf0, 1); m_at(RDI, 0); rm(0, 0xc1 | E0F, RSI); mov_rr(0, RDI, RSI); }
    else { return false; }
    e(0xc3, 1);
    return true;
}

// The compiled runtime: its size, where its functions start, the calls in them,
// the exported ones, segments, code. A program gets the functions it needs.
var blob: u8[>..] = [];
fn word(x: i64) { for i in 8 { blob.push((x >> (i * 8)) as! u8); } }
var from_blob: i64 = 0; // the read position
var segments_at: i64[>..] = [];
fn read_word(b: const u8[:]) -> i64 {
    var v: i64 = 0;
    for i in 8 { v |= (b[from_blob + i] as i64) << (i * 8); }
    from_blob += 8;
    return v;
}
// The kinds of a function's parameters and its result: whole numbers, f32 and
// f64. The result is in the lowest two bits.
fn shape(f: i64) -> i64 {
    let t = types[funcs[f]];
    if t.np > 7 || t.nr > 1 { return -1; }
    var v: i64 = 1;
    for x in tys[t.params..t.params + t.np] { v = v * 4 + (if x < 3 { 1 } else { x - 1 }); }
    return v * 4 + (if t.nr == 0 { 0 } else { let x: i64 = tys[t.results]; if x < 3 { 1 } else { x - 1 } });
}
// If a program with a memory of 32 bits gives each slice as one i64.
fn packed(have: i64, f: i64) -> bool {
    let t = types[funcs[f]];
    if mem64 || t.np == 0 || t.np > 3 { return false; }
    var v: i64 = 1;
    for x in tys[t.params..t.params + t.np] { if x != I64 { return false; } v = v * 16 + 5; }
    return have / 4 == v && (t.nr == 0 || shape(f) % 4 == have % 4);
}
fn write_runtime(base: i64) {
    word(at - HEADERS);
    word(funcs.len + 1);
    word(0); // the small routines before the functions
    for i in funcs.len { word(fn_at[SHARED + i] - HEADERS); }
    word((rel_at - SHARED) / 2);
    for i in (rel_at - SHARED) / 2 {
        let f: i64 = rel[SHARED + i * 2 + 1];
        word(rel[SHARED + i * 2] - HEADERS);
        word((if f >= RT { rt_at[f - RT] } else { fn_at[SHARED + f] as i64 }) - HEADERS);
    }
    word(exports.len);
    for x in exports {
        word(x.name_len); blob.append(src[x.name..x.name + x.name_len]);
        word(if x.kind == 0 { x.index + 1 } else { 0 });
        word(if x.kind == 0 { shape(x.index) } else { 0 });
    }
    let code_end = at;
    image(base);
    word(segments.len);
    for s in segments { word(s.address); word(s.size); word(s.len); blob.append(out[s.start..s.start + s.len]); }
    blob.append(out[HEADERS..code_end]);
}
struct Piece { start: i64, calls: i64, to: i64 = 0 } // to: where it is in the program, or 0
struct Call { pos: i64, to: i64 }
struct Entry { name: i64, len: i64, piece: i64, shape: i64, base: i64 }
var names: u8[>..] = [];
var texts: u8[>..] = []; // the code of the runtime and of the host module
var pieces: Piece[>..] = [];
var calls: Call[>..] = [];
var wanted: i64[>..] = [];
var entries: Entry[>..] = [];
var used: bool[>..] = []; // imports
fn use_import(f: i64) { if f >= 0 && f < used.len { used[f] = true; } }
fn piece_at(pos: i64) -> i64 {
    var lo: i64 = 0; var hi = pieces.len - 1;
    while lo + 1 < hi { let m = (lo + hi) / 2; if pieces[m].start <= pos { lo = m; } else { hi = m; } }
    return lo;
}
fn want(k: i64) { if pieces[k].to == 0 { pieces[k].to = 1; wanted.push(k); } }
fn find_entry(name: const u8[:]) -> i64 {
    for x, i in entries { if names[x.name..x.name + x.len] == name { return i; } }
    return -1;
}
fn full_name(m: Import) -> u8[>..] {
    var s: u8[>..] = [];
    s.append(src[m.mod..m.mod + m.mod_len]);
    if mem64 && s == "wasi_snapshot_preview1" { fail("WASI is for memories of 32 bits"); }
    s.push('_');
    s.append(src[m.name..m.name + m.name_len]);
    return s;
}
// Adds a compiled runtime, or a host module, whose functions are in "env".
fn read_runtime(b: const u8[:], prefix: const u8[:], base: i64) {
    from_blob = 0;
    let size = read_word(b);
    let shift = texts.len; let first = pieces.len;
    texts.append(b[b.len - size..]);
    for _ in read_word(b) { pieces.push(Piece { start: shift + read_word(b), calls: 0 }); }
    pieces.push(Piece { start: shift + size, calls: 0 });
    var k = first;
    for _ in read_word(b) {
        let c = Call { pos: shift + read_word(b), to: shift + read_word(b) };
        while k < pieces.len && pieces[k].start <= c.pos { pieces[k].calls = calls.len; k += 1; }
        calls.push(c);
    }
    while k < pieces.len { pieces[k].calls = calls.len; k += 1; }
    for _ in read_word(b) {
        let n = read_word(b);
        let name = names.len;
        names.append(prefix); names.append(b[from_blob..from_blob + n]);
        from_blob += n;
        entries.push(Entry { name: name, len: names.len - name, piece: first + read_word(b), shape: read_word(b), base: base });
    }
    segments_at.push(from_blob);
}
// Copies the functions of the runtime that the program can reach.
fn copy_runtime() {
    for name in ["_start", "begin", "trap", "goose_exit"] { want(entries[find_entry(name)].piece); }
    let start = find_entry("env__start");
    if start >= 0 { want(entries[start].piece); }
    for m, i in imports {
        if !used[i] { continue; }
        var name = full_name(m);
        let to = find_entry(name);
        if to < 0 { name.append(" is not supported as an import"); fail(name); }
        // A result may be left out.
        let have = entries[to].shape; let mine = shape(i);
        if mine < 0 || mine != have && mine != (have & -4) && !packed(have, i) { name.append(" is not supported as an import with these types"); fail(name); }
        want(entries[to].piece);
    }
    copy_pieces();
}
fn copy_pieces() {
    var k: i64 = 0;
    while k < wanted.len {
        let x = pieces[wanted[k]]; let next = pieces[wanted[k] + 1];
        while (at & 15) != 0 { e(0xcc, 1); }
        pieces[wanted[k]].to = at;
        copy_from(out[at..at + next.start - x.start], texts[x.start..next.start]);
        at += next.start - x.start;
        for c in calls[x.calls..next.calls] { want(piece_at(c.to)); }
        k += 1;
    }
    for w in wanted {
        let x = pieces[w];
        for c in calls[x.calls..pieces[w + 1].calls] {
            let y = pieces[piece_at(c.to)];
            let pos = c.pos - x.start + x.to;
            patch32(pos, c.to - y.start + y.to - pos - 4);
        }
    }
}
fn runtime_segments(b: const u8[:], from: i64) {
    from_blob = from;
    for _ in read_word(b) {
        let address = read_word(b); let size = read_word(b); let len = read_word(b);
        let start = file_place(address);
        copy_from(out[start..start + len], b[from_blob..from_blob + len]);
        at = start + len;
        from_blob += len;
        segments.push(Segment { address: address, start: start, len: len, size: size, flags: 6 });
    }
}
fn entry(name: const u8[:]) -> i64 { return pieces[entries[find_entry(name)].piece].to; }

fn import_stubs(own: bool, module: bool) {
    for m, i in imports {
        if !own && !used[i] { continue; }
        while (at & 7) != 0 { e(0xcc, 1); }
        fn_at[SHARED + i] = at as! u32;
        if own && primitive(src[m.name..m.name + m.name_len]) { continue; }
        let full = full_name(m);
        if own {
            // A host module can't print and has nothing to end but the program.
            if module { host_failure(); continue; }
            let f = find_export(if full == "goose_abort" { "own_abort" } else { full[..] }, 0);
            if f < 0 { fail(full); }
            call_to(f);
        } else {
            let t = types[m.ty];
            let x = entries[find_entry(full)];
            if packed(x.shape, i) {
                let regs: i64[6] = [RDI, RSI, RDX, R8, R9, R10];
                for k in t.np {
                    let from = regs[t.np - 1 - k]; let to = (t.np - 1 - k) * 2;
                    mov_rr(1, regs[to + 1], from); rr(1, 0xc1, 5, regs[to + 1]); e(32, 1); mov_rr(0, regs[to], from);
                }
            }
            push_r(R15); mov_ri(R15, x.base); call_at(pieces[x.piece].to); pop_r(R15);
            if t.nr == 1 && tys[t.results] == I32 { mov_rr(0, RDI, RDI); }
        }
        e(0xc3, 1);
    }
}
fn uncaught() { if throws() { let ok = short(AE); e(0x0b0f, 2); land(ok); } }
fn start_stub(trust: bool) -> i64 {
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
    mov_ri(R10, if trust { 1 } else { 0 });
    call_at(entry("begin"));
    if find_entry("env__start") >= 0 { mov_ri(R15, USER_BASE); call_at(entry("env__start")); }
    mov_ri(R15, BASE);
    if start_fn >= 0 { call_to(start_fn); uncaught(); }
    let main = find_export("_start", 0);
    if main >= 0 && main != start_fn { call_to(main); uncaught(); }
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
    let below = 16 + (globals.len + cells.len) * 8;
    var from = base - below;
    at = file_place(from);
    segments.push(Segment { address: from, start: at, len: below, size: below, flags: 6 });
    for i in cells.len { e(cells[cells.len - 1 - i] as! u64, 8); }
    for i in globals.len {
        let g = globals[globals.len - 1 - i];
        e(g.value as! u64, 8);
    }
    e(0, 8); e(mem_min as! u64, 8);
    var gap: i64 = 4096;
    while true {
        var n: i64 = 0; var end: i64 = 0;
        for d in datas {
            if d.dest - end >= gap { n += 1; }
            end = d.dest + d.len;
        }
        if n < 12 { break; }
        gap *= 2;
    }
    var end: i64 = 0; // of the data so far, in memory
    for d in datas {
        if d.dest - end >= gap {
            // The part before gets zeros up to this page.
            let s .= segments[segments.len - 1];
            s.size = ((base + d.dest) & -4096) - s.address;
            // All of its first page is seen, so nothing else may be there.
            at = file_place(0);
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
