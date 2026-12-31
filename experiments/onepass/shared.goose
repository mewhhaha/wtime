// A shared library instead of an executable, with the C interface that wtime's
// have: machine code around the functions of library.goose, the description
// that they read, and the file.
import std;
import asm;
import wasm;
import ir;
import emit;
import elf;

let NAMES: const u8[:][23] = [
    "abi_version", "trap_message", "import_count", "import_name", "new", "drop", "call_export", "call_allocate",
    "call_reset", "call_finish_invocation", "mem_data", "mem_grow", "get_global", "set_global", "active_mem_data",
    "active_allocate", "active_reset", "active_get_global", "bind_ro_memory", "unbind_ro_memory", "bind_rw_memory",
    "unbind_rw_memory", "call_pure_worker",
];
let TRAPS: const u8[:][22] = [
    "Trap: unreachable", "Trap: out of bounds", "Trap: table out of bounds", "Trap: indirect call type mismatch",
    "Trap: integer divide by zero", "Trap: integer overflow", "Trap: invalid integer conversion",
    "ResourceLimit: call depth exhausted", "ResourceLimit: memory too large", "ResourceLimit: memory allocation overflow",
    "ResourceLimit: memory limit", "ResourceLimit: memory allocation failed", "module does not export _start",
    "Host: function value count mismatch", "'_start' is not a function", "Host: argument type mismatch",
    "host import result does not fit its declared type", "callback produced results when it shouldn't",
    "Host: host failure", "program exit", "Host: generator raised StopIteration", "Unsupported CPU ISA",
];
var facts_at: i64[23] = [0; 23]; // the words of the description
var needs_facts: i64[>..] = [];  // where the code needs its address
var symbols: i64[>..] = [];

// What tells the compiler about libraries, after the module is read.
fn library_setup() {
    limit = 1 << 33; safe_bits = 34;
    first_global = -120;
    // Workers have globals of their own but use the memory of another instance.
    if imports.len > 0 { for f in table { if f > 0 && worker_size(f as i64 - 1) != 0 { ctx = R14; } } }
    for m, i in imports {
        let t = types[m.ty];
        if t.np > 2 || t.nr > 1 || (t.np == 2 && strict[t.params] != REF) || (t.np > 0 && strict[t.params + t.np - 1] == V128) || (t.nr == 1 && strict[t.results] == V128) {
            fail("a function of the host has unsupported types: import", i);
        }
    }
}
// The size of the numbers of a function that workers can call, else 0.
fn worker_size(f: i64) -> i64 {
    let t = types[funcs[f]];
    if f < imports.len || t.np != 4 || t.nr != 1 { return 0; }
    let ty: i64 = strict[t.results];
    for x in strict[t.params..t.params + 4] { if x != ty { return 0; } }
    return if ty == I32 { 4 } else if ty == I64 { 8 } else { 0 };
}

fn mxcsr(load: bool, base: i64, disp: i64) { m_at(base, disp); rm(0, 0xae | E0F, if load { 2 } else { 3 }); }
fn vzeroupper() { e(0x77f8c5, 3); }
fn number_to_float(x: i64, r: i64) { vrr(1, 1, 1, 0x6e, x, 0, r); }
fn number_from_float(r: i64, x: i64) { vrr(1, 1, 1, 0x7e, x, 0, r); }
fn enter_stub() {
    // Runs the function at RDX for the instance in RDI on the stack in RSI. Gives 0, or a trap.
    facts_at[2] = at;
    for r in [3, 5, 12, 13, 14, 15] { push_r(r); }
    m_at(RDI, HOST_SP); rm(0, 0xff, 6);
    alu_ri(1, 5, RSP, 8);
    mxcsr(false, RSP, 0);
    m_at(RSP, 4); rm(0, 0xc7, 0); e32(0x1f80);
    mxcsr(true, RSP, 4);
    m_at(RDI, HOST_SP); rm(1, 0x89, RSP);
    mov_rr(1, ctx, RDI);
    ld(R15, RDI, -24);
    mov_rr(1, RSP, RSI);
    mov_rr(1, RAX, RDX);
    ld(RDI, ctx, ARGS); ld(RSI, ctx, ARGS + 8); ld(RDX, ctx, ARGS + 16); ld(R8, ctx, ARGS + 24);
    number_to_float(0, RDI);
    rr(0, 0xff, 2, RAX);
    uncaught();
    m_at(ctx, ARGS); rm(1, 0x89, RDI);
    number_from_float(RDI, 0);
    m_at(ctx, ARGS + 8); rm(1, 0x89, RDI);
    mov_ri(RDI, 0);
    // A trap comes here with its number.
    facts_at[3] = at;
    vzeroupper();
    ld(RSP, ctx, HOST_SP);
    mxcsr(true, RSP, 0);
    alu_ri(1, 0, RSP, 8);
    m_at(ctx, HOST_SP); rm(0, 0x8f, 0);
    for r in [15, 14, 13, 12, 5, 3] { pop_r(r); }
    e(0xc3, 1);
}
fn set_state(v: i64) { m_at(ctx, -32); rm(1, 0xc7, 0); e32(v); }
fn callback_stubs() {
    // Calls function EDX of the host with a reference in RCX and a number in R8.
    let call = at;
    ld(RAX, ctx, -72);
    rr(1, 0x85, RAX, RAX);
    let some = short(NZ);
    let failed = at;
    host_failure();
    land(some);
    mov_rr(1, R11, RSP);
    ld(RSP, ctx, HOST_SP);
    mxcsr(true, RSP, 0);
    alu_ri(1, 5, RSP, 32); alu_ri(1, 4, RSP, -16);
    m_at(RSP, 0); rm(1, 0x89, ctx);
    m_at(RSP, 8); rm(1, 0x89, R15);
    m_at(RSP, 16); rm(1, 0xc7, 0); e32(0);
    m_at(RSP, 24); rm(1, 0x89, R11);
    set_state(2);
    ld(RDI, ctx, -64); mov_rr(1, RSI, RSP);
    m_at(RSP, 16); rm(1, 0x8d, R9);
    vzeroupper();
    rr(0, 0xff, 2, RAX);
    ld(RCX, ctx, HOST_SP);
    mxcsr(true, RCX, 4);
    ld(RDI, RSP, 16); ld(RSP, RSP, 24);
    set_state(1);
    rr(0, 0x85, RAX, RAX);
    back(NZ, failed);
    e(0xc3, 1);
    for m, i in imports {
        if !used[i] { continue; }
        while (at & 7) != 0 { e(0xcc, 1); }
        fn_at[SHARED + i] = at as! u32;
        // Workers can't share memory that they may write.
        if src[m.mod..m.mod + m.mod_len] == "squid:par" && src[m.name..m.name + m.name_len] == "dispatch" {
            for v in views { if v.role == WRITES { m_at(ctx, view_words(v) - 16); alu_mi(1, 7, 0); let ok = short(Z); host_failure(); land(ok); } }
        }
        let t = types[m.ty];
        mov_ri(RCX, 0); mov_ri(R8, 0);
        var next = RDI;
        for x in strict[t.params..t.params + t.np] {
            if x == REF && next == RDI { mov_rr(1, RCX, RDI); next = RSI; }
            else if x == F32 || x == F64 { number_from_float(R8, 0); if x == F32 { mov_rr(0, R8, R8); } }
            else { mov_rr(if x == I32 { 0 } else { 1 }, R8, next); }
        }
        mov_ri(RDX, i);
        call_at(call);
        if t.nr == 1 {
            let r: i64 = strict[t.results];
            if r == F32 || r == F64 { number_to_float(0, RDI); } else if r == I32 { mov_rr(0, RDI, RDI); }
        }
        e(0xc3, 1);
    }
}
fn facts_to(r: i64) { needs_facts.push(lea_at(r)); }
// All that a library has besides its functions. Traps can only come from the first part.
fn library_code() {
    enter_stub();
    callback_stubs();
    facts_at[0] = HEADERS; facts_at[1] = at;
    for x in NAMES { want(entries[find_entry(str("lib_", x))].piece); }
    want(entries[find_entry("lib_signal")].piece);
    copy_pieces();
    for x in NAMES {
        while (at & 15) != 0 { e(0xcc, 1); }
        symbols.push(at);
        // From the registers of C to ours, behind the description.
        let from: i64[6] = [R9, R8, RCX, RDX, RSI, RDI]; let to: i64[6] = [R11, R10, R9, R8, RDX, RSI];
        for i in 6 { mov_rr(1, to[i], from[i]); }
        facts_to(RDI);
        call_at(entry(str("lib_", x)));
        mov_rr(1, RAX, RDI);
        e(0xc3, 1);
    }
    facts_at[4] = at;
    push_r(RDI); push_r(RSI); push_r(RDX);
    mov_rr(1, R8, RDX); mov_rr(1, RDX, RSI); mov_rr(1, RSI, RDI);
    facts_to(RDI);
    call_at(entry("lib_signal"));
    mov_rr(1, RAX, RDI);
    pop_r(RDX); pop_r(RSI); pop_r(RDI);
    rr(1, 0x85, RAX, RAX);
    let more = short(NZ);
    e(0xc3, 1);
    land(more);
    rr(0, 0xff, 4, RAX);
    facts_at[5] = at;
    mov_ri(RAX, 15); syscall();
}

fn w(v: i64) { e(v as! u64, 8); }
fn align(n: i64) { while (at & (n - 1)) != 0 { e(0, 1); } }
fn bytes(x: const u8[:]) -> i64 { let from = at; copy_from(out[at..at + x.len], x); at += x.len; return from; }
struct Name { at: i64, len: i64, a: i64, b: i64, c: i64 }
fn table_of(k: i64, base: i64, names: Name[>..]&) {
    sort(names) { x, y => x.len < y.len || (x.len == y.len && compare(out[x.at..x.at + x.len], out[y.at..y.at + y.len]) < 0) };
    align(8); facts_at[k] = at;
    w(names.len);
    for x in names { w(x.at - base); w(x.len); w(x.a); w(x.b); w(x.c); }
}
fn view_words(v: View) -> i64 { return first_global - cell(v.cell) * 8; }
fn fixed_call(name: const u8[:], base: i64, np: i64) -> i64 {
    for prefix in ["wtime:", "squid:"] {
        let f = find_export(str(prefix, name), 0);
        if f < 0 { continue; }
        let t = types[funcs[f]];
        if t.np == np && t.nr == 1 && strict[t.results] == I32 && (np == 0 || strict[t.params] == I32) { return fn_at[SHARED + f] - base; }
    }
    return 0;
}
// The description of the library, and what its instances start with.
fn library_data() -> i64 {
    align(8);
    let base = at;
    at += facts_at.len * 8;
    for i in 6 { facts_at[i] -= base; }
    let below = 0 - first_global - 8 + (globals.len + cells.len) * 8;
    facts_at[7] = (below + 4095) & -4096;
    facts_at[8] = mem_min;
    facts_at[9] = if has_memory { min(mem_max, limit >> mem_shift) } else { 0 };
    facts_at[10] = if !has_memory { 0 } else if mem64 { max(mem_min, (1 << 33) >> mem_shift) } else { max(mem_min, 1 << (32 - mem_shift)) };
    facts_at[11] = mem_shift;
    if start_fn >= 0 { facts_at[12] = fn_at[SHARED + start_fn] - base; }
    // The globals, then the memory.
    var seeds: Data[>..] = [];
    seeds.push(Data { start: at, len: (globals.len + cells.len) * 8, dest: 0 - below });
    for i in cells.len { w(cells[cells.len - 1 - i]); }
    for i in globals.len { w(globals[globals.len - 1 - i].value); }
    for d in datas { seeds.push(Data { start: bytes(src[d.start..d.start + d.len]), len: d.len, dest: d.dest }); }
    align(8); facts_at[13] = at;
    w(seeds.len);
    for s in seeds { w(s.dest); w(s.len); w(s.start - base); }
    var list: Name[>..] = [];
    for x in exports {
        let t = types[funcs[if x.kind == 0 { x.index } else { 0 }]];
        if x.kind != 0 || t.np > 1 || t.nr > 1 || (t.np == 1 && strict[t.params] == V128) || (t.nr == 1 && strict[t.results] == V128) { continue; }
        let p0 = if t.np == 1 { strict[t.params] as i64 } else { 0 }; let r = if t.nr == 1 { strict[t.results] as i64 } else { 0 };
        let how = (if p0 == I32 || p0 == F32 { 1 } else { 0 }) | (if r == I32 || r == F32 { 2 } else { 0 }) | (if r == F32 || r == F64 { 4 } else { 0 }) | (if r == 0 { 8 } else { 0 });
        list.push(Name { at: bytes(src[x.name..x.name + x.name_len]), len: x.name_len, a: fn_at[SHARED + x.index] - base, b: how, c: 0 });
    }
    table_of(14, base, list);
    list.clear();
    for x in exports {
        if x.kind != 3 { continue; }
        let g: i64 = global_at[x.index];
        let ty = global_type(g);
        if ty == V128 { continue; }
        list.push(Name { at: bytes(src[x.name..x.name + x.name_len]), len: x.name_len, a: first_global - g * 8, b: if ty == REF { 4 } else { ty - 1 }, c: if globals[g].mutable { 1 } else { 0 } });
    }
    table_of(15, base, list);
    facts_at[16] = fixed_call("allocate", base, 1); facts_at[17] = fixed_call("reset", base, 1); facts_at[18] = fixed_call("finish_invocation", base, 0);
    var places: i64[>..] = [];
    for m in imports { places.push(bytes(src[m.mod..m.mod + m.mod_len])); places.push(bytes(src[m.name..m.name + m.name_len])); }
    align(8); facts_at[19] = at;
    w(imports.len);
    for m, i in imports { w(places[i * 2] - base); w(m.mod_len); w(places[i * 2 + 1] - base); w(m.name_len); }
    places.clear();
    for x in TRAPS { places.push(bytes(x)); }
    align(8); facts_at[20] = at;
    w(TRAPS.len);
    for x, i in TRAPS { w(places[i] - base); w(x.len); }
    facts_at[21] = at;
    w(views.len);
    for v, i in views { w(i + 1); w(if v.role == WRITES { 1 } else { 0 }); w(v.most << 16); w(view_words(v)); }
    facts_at[22] = at;
    w(table.len);
    for f in table {
        let n = if f == 0 { 0 } else { worker_size(f as i64 - 1) };
        w(if n == 0 { 0 } else { fn_at[SHARED + f as i64 - 1] - base }); w(n);
    }
    for i in 13..23 { if i < 16 || i > 18 { facts_at[i] -= base; } }
    for x in needs_facts { point(x, base); }
    return base;
}
// The headers and the tables for the linker of the system. Everything is where
// it is in the file, but the last part, which is written to, is a page behind.
const LATER: i64 = 4096;
fn library_file() {
    let base = library_data();
    var texts_at: i64[>..] = [];
    let strings = at;
    e(0, 1);
    for x in NAMES { texts_at.push(at - strings); let _ = bytes(str("wtime_aot_", x)); e(0, 1); }
    let strings_end = at;
    align(8);
    let syms = at;
    w(0); w(0); w(0);
    for x, i in symbols { e32(texts_at[i]); e(0x10012, 4); w(x); w(0); }
    let hash = at;
    // One list of all.
    e32(1); e32(NAMES.len + 1); e32(1); e32(0);
    for i in NAMES.len { e32(if i + 1 < NAMES.len { i + 2 } else { 0 }); }
    align(8);
    let end = at;
    for x in [4, hash + 0, 5, strings, 6, syms, 10, strings_end - strings, 11, 24, 0x6ffffffb, 8, 0, 0] { w(x); }
    let own = at;
    facts_at[6] = own + LATER - base;
    at = base;
    for x in facts_at { w(x); }
    at = 0;
    e(0x00010102464c457f, 8); w(0);
    e(0x3e0003, 4); e32(1);
    w(0); w(64); w(0);
    e32(0); e(0x380040, 4); e(4, 2); e(0, 6);
    segment(5, 0, 0, end, end);
    segment(6, end, end + LATER, own - end, own - end + 256);
    e32(2); e32(6); w(end); w(end + LATER); w(end + LATER); w(own - end); w(own - end); w(8);
    e32(0x6474e551); e32(6); for _ in 5 { w(0); } w(16);
    at = own;
}
