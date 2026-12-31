// Reads the sections of a module. Function bodies stay bytes until a worker
// compiles them.
import std;
import asm;

const FULL: i64 = 1 << 42; // the most bytes of a program's memory, and also where it is
// A shared library can have many memories, so it reserves less for each.
var library = false;
var limit: i64 = FULL; // the most bytes
var safe_bits: i64 = 43; // addresses below 2^safe_bits need no check: they are in memory or fault
const I32: i64 = 1; const I64: i64 = 2; const F32: i64 = 3; const F64: i64 = 4; const V128: i64 = 5; const REF: i64 = 6;

struct FType { params: i64, np: i64, results: i64, nr: i64 }
struct Import { mod: i64, mod_len: i64, name: i64, name_len: i64, ty: i64 }
struct Global { ty: i64, mutable: bool, value: i64, wide: bool = false, ref: bool = false }
struct Export { name: i64, name_len: i64, kind: i64, index: i64 }
struct Data { start: i64, len: i64, dest: i64 }
struct Body { start: i64, end: i64 }
struct Tag { ty: i64, cell: i64 }
struct Table { size: i64, cell: i64 } // cell: -1 if it is of functions
struct View { cell: i64, most: i64, role: i64 = 0 } // memory of the host, with three cells: see library.goose
const READS: i64 = 1; const WRITES: i64 = 2; // the roles

var src: u8[>..] = [];
var p: i64 = 0; // the read position, in sections and in bodies
var types: FType[>..] = [];
var tys: u8[>..] = [];
var strict: u8[>..] = []; // the same types, but references of the host aren't whole numbers
var imports: Import[>..] = [];
var funcs: u32[>..] = []; // the type of each function, imports first
var bodies: Body[>..] = [];
var globals: Global[>..] = []; // two for a v128, and wide for the first of them
var global_at: u32[>..] = [];
var exports: Export[>..] = [];
var datas: Data[>..] = [];
var passive: Data[>..] = []; // all segments. Those that are in memory from the start have no length
var tags: Tag[>..] = [];
// Cells are like globals, but not the program's own: which exception is on its
// way, what it carries, and how long each data segment still is.
var cells: i64[>..] = [];
var table: u32[>..] = []; // function + 1
var lists: Table[>..] = []; var views: View[>..] = []; var has_memory = false;
var mem_min: i64 = 0; var mem_max: i64 = 0; var mem64 = false; var mem_shift: i64 = 16;
var start_fn: i64 = -1;
var segment_cell: i64 = 0; var needs_count = false; // whether the number of segments was told before the code
var canon: i64[>..] = []; // equal types have equal numbers

fn fail(a: const u8[:], n: i64 = -1) {
    var s: u8[>..] = [];
    format(s, "onepass: ", a);
    if n >= 0 { format(s, " ", n); }
    s.push(10);
    complain(s);
    exit(1);
}
extern fn complain(s: const u8[:]) = "gs_os_write_stderr";

inline fn byte() -> i64 { let b = src[p]; p += 1; return b; }
// A number of at most so many bits. The last byte may not have more.
fn leb_more(first: i64, bits: i64, signed: bool) -> i64 {
    var v = first & 127;
    var s: i64 = 7;
    while true {
        let b = byte();
        v |= (b & 127) << s;
        if s + 7 >= bits {
            let top = b >> (bits - s - (if signed { 1 } else { 0 }));
            if b >= 128 || (top != 0 && !(signed && top == 127 >> (bits - s - 1))) { fail("a number is too large at", p); }
        }
        s += 7;
        if b < 128 { if signed && s < 64 && (b & 64) != 0 { v |= (-1) << s; } break; }
    }
    return v;
}
inline fn u() -> i64 { let b = byte(); return if b < 128 { b } else { leb_more(b, 32, false) }; }
inline fn u64_leb() -> i64 { let b = byte(); return if b < 128 { b } else { leb_more(b, 64, false) }; }
inline fn sleb(bits: i64) -> i64 { let b = byte(); return if b < 128 { (b << 57) >> 57 } else { leb_more(b, bits, true) }; }
inline fn skip_leb() { while byte() >= 128 {} }
fn fixed(n: i64) -> i64 {
    var v: i64 = 0;
    for i in n { v |= byte() << (i * 8); }
    return v;
}

fn val_type(b: i64) -> i64 {
    if b == 0x7f { return I32; }
    if b == 0x7e { return I64; }
    if b == 0x7d { return F32; }
    if b == 0x7c { return F64; }
    if b == 0x7b { return V128; }
    if b == 0x6f { return REF; }
    fail("unsupported value type", b);
    return 0;
}

// A constant expression of one instruction.
fn global_type(g: i64) -> i64 { return if globals[g].wide { V128 } else if globals[g].ref { REF } else { globals[g].ty }; }
var const_high: i64 = 0; // the upper half of a v128
fn const_expr(ty: i64) -> i64 {
    var v: i64 = 0; var is: i64 = 0;
    let op = byte();
    if op == 0x41 { is = I32; v = sleb(32) & 0xffffffff; }
    else if op == 0x42 { is = I64; v = sleb(64); }
    else if op == 0x43 { is = F32; v = fixed(4); }
    else if op == 0x44 { is = F64; v = fixed(8); }
    else if op == 0x23 {
        let k = u();
        if k >= global_at.len || globals[global_at[k]].mutable { fail("no such constant global at", p); }
        let g: i64 = global_at[k];
        is = global_type(g); v = globals[g].value;
        if is == V128 { const_high = globals[g + 1].value; }
    }
    else if op == 0xd0 && byte() == 0x6f { is = REF; }
    else if op == 0xfd && u() == 12 { is = V128; v = fixed(8); const_high = fixed(8); }
    else { fail("unsupported constant at", p); }
    if is != ty { fail("a constant has the wrong type at", p); }
    if byte() != 0x0b { fail("unsupported constant at", p); }
    return v;
}
fn memory() {
    let flags = byte();
    if has_memory {
        let least = u();
        if flags != 1 || least != 0 { fail("a memory of the host needs 32 bits, a minimum of 0 and a maximum"); }
        views.push(View { cell: new_cells(3), most: u() });
        if views.len > 100 { fail("too many memories"); }
        return;
    }
    has_memory = true;
    if flags > 15 { fail("bad limits at", p); }
    if (flags & 2) != 0 { fail("shared memories are unsupported"); }
    mem64 = (flags & 4) != 0;
    mem_min = u64_leb();
    let limited = (flags & 1) != 0;
    let hi = if limited { u64_leb() } else { 0 };
    if (flags & 8) != 0 { mem_shift = u(); if mem_shift != 0 && mem_shift != 16 { fail("bad page size at", p); } if mem_shift == 0 { fail("pages of one byte are unsupported"); } }
    let top = (if mem64 { FULL } else { 1 << 32 }) >> mem_shift;
    if limited && (hi < mem_min || (hi > top && (!mem64 || hi > 1 << (64 - mem_shift)))) { fail("bad memory size at", p); }
    if mem_min < 0 || mem_min > top { fail("bad or unsupported memory size at", p); }
    mem_max = if !limited || hi > top { top } else { hi };
}
fn new_cells(n: i64) -> i64 {
    // The first one says which exception is on its way.
    if cells.len == 0 { cells.push(0); }
    let first = cells.len;
    cells.resize(first + n, 0);
    return first;
}
// The first table is of functions, and more tables are of references, or empty.
fn table_section() {
    let of = byte();
    let flags = byte();
    if flags > 7 { fail("bad limits at", p); }
    if flags > 1 || (of != 0x70 && of != 0x6f) { fail("unsupported table"); }
    let n = u();
    if flags == 1 && u() < n { fail("bad table size at", p); }
    if of == 0x6f {
        if n > 4096 { fail("a table of references is too large"); }
        lists.push(Table { size: n, cell: new_cells(n) });
        return;
    }
    if n > 10000000 { fail("the table is too large"); }
    if lists.len > 0 && n > 0 { fail("only one table of functions is supported"); }
    lists.push(Table { size: n, cell: -1 });
    table.resize(n, 0);
}
fn add_type(t: i64) { strict.push(t as! u8); tys.push((if t == REF { I64 } else { t }) as! u8); }
fn type_list() -> i64, i64 {
    let a = tys.len;
    let n = u();
    if n > 1000 { fail("a type is too long at", p); }
    for _ in n { add_type(val_type(byte())); }
    return a, n;
}
// Keeps the data in order. Where segments overlap, the last one counts.
fn add_data(d: Data) {
    if d.len == 0 { return; }
    let end = d.dest + d.len;
    if datas.len == 0 || datas[datas.len - 1].dest + datas[datas.len - 1].len <= d.dest { datas.push(d); return; }
    var kept: Data[>..] = []; var placed = false;
    for o in datas {
        if o.dest < d.dest { kept.push(Data { start: o.start, len: min(o.len, d.dest - o.dest), dest: o.dest }); }
        if !placed && o.dest + o.len > d.dest { kept.push(d); placed = true; }
        let cut = max(end - o.dest, 0);
        if cut < o.len { kept.push(Data { start: o.start + cut, len: o.len - cut, dest: o.dest + cut }); }
    }
    datas.clear();
    for x in kept { datas.push(x); }
}
// Jumps over so many bytes and gives their start.
fn part(n: i64, end: i64) -> i64 {
    if n > end - p { fail("a section is cut off at", p); }
    p += n;
    return p - n;
}
fn name(end: i64) -> i64, i64 {
    let n = u();
    let a = part(n, end);
    var more: i64 = 0; var lo: i64 = 0; var least: i64 = 0; // of the letter in UTF-8
    for i in a..a + n {
        let c: i64 = src[i];
        if more > 0 {
            if (c & 0xc0) != 0x80 { fail("a name isn't UTF-8 at", i); }
            lo = (lo << 6) | (c & 63); more -= 1;
            if more == 0 && (lo < least || lo > 0x10ffff || (lo >> 11) == 27) { fail("a name isn't UTF-8 at", i); }
        }
        else if c < 0x80 {}
        else if c >= 0xc0 && c < 0xe0 { more = 1; lo = c & 31; least = 0x80; }
        else if c >= 0xe0 && c < 0xf0 { more = 2; lo = c & 15; least = 0x800; }
        else if c >= 0xf0 && c < 0xf8 { more = 3; lo = c & 7; least = 0x10000; }
        else { fail("a name isn't UTF-8 at", i); }
    }
    if more > 0 { fail("a name isn't UTF-8 at", p); }
    return a, n;
}
// All functions of a program with exceptions tell with the carry flag if they
// return or throw.
fn throws() -> bool { return tags.len > 0; }
fn cell(k: i64) -> i64 { return globals.len + k; }
fn signature() -> i64 {
    let t = u();
    if t >= types.len { fail("there is no such type at", p); }
    return t;
}

fn read_module() {
    let size = src.len;
    if size < 8 || src[0] != 0 || src[1] != 'a' || src[2] != 's' || src[3] != 'm' || src[4] != 1 || src[5] != 0 || src[6] != 0 || src[7] != 0 { fail("not a Wasm module"); }
    src.resize(size + 64, 0); // so that reading past the end is harmless until it is noticed
    for t in 1..7 { add_type(t); } // for blocks with a single result
    p = 8;
    var last: i64 = 0; var data_count: i64 = -1; var defined: i64 = 0; var segment_count: i64 = 0;
    let order: u8[14] = [0, 1, 2, 3, 4, 5, 7, 8, 9, 10, 12, 13, 11, 6];
    while p < size {
        let id = byte();
        let n = u();
        if n > size - p { fail("a section is cut off at", p); }
        let end = p + n;
        if id == 0 { let _ = name(end); p = end; continue; }
        if id > 13 { fail("unsupported section", id); }
        if order[id] <= last { fail("a section is out of order at", p); }
        last = order[id];
        if id == 8 {
            start_fn = u();
            if start_fn >= funcs.len { fail("there is no such start function"); }
            let t = types[funcs[start_fn]];
            if t.np + t.nr > 0 { fail("the start function has a wrong type"); }
        } else if id == 12 { data_count = u(); }
        else { for _ in u() {
            if p >= end { fail("a section is cut off at", p); }
            if id == 1 {
                if byte() != 0x60 { fail("unsupported type at", p); }
                let a, np = type_list();
                let r, nr = type_list();
                types.push(FType { params: a, np: np, results: r, nr: nr });
            } else if id == 2 {
                let ma, ml = name(end);
                let na, nl = name(end);
                if byte() != 0 { fail("only functions can be imported"); }
                let t = signature();
                imports.push(Import { mod: ma, mod_len: ml, name: na, name_len: nl, ty: t });
                funcs.push(t as! u32);
            } else if id == 3 { funcs.push(signature() as! u32); defined += 1; }
            else if id == 4 { table_section(); }
            else if id == 5 { memory(); }
            else if id == 6 {
                let ty = val_type(byte());
                let mutable = byte();
                if mutable > 1 { fail("bad global at", p); }
                global_at.push(globals.len as! u32);
                let wide = ty == V128;
                globals.push(Global { ty: if wide || ty == REF { I64 } else { ty }, mutable: mutable == 1, value: const_expr(ty), wide: wide, ref: ty == REF });
                if wide { globals.push(Global { ty: I64, mutable: mutable == 1, value: const_high }); }
            } else if id == 7 {
                let na, nl = name(end);
                let kind = byte(); let index = u();
                let count = if kind == 0 { funcs.len } else if kind == 1 { lists.len } else if kind == 2 { views.len + (if has_memory { 1 } else { 0 }) } else if kind == 3 { global_at.len } else if kind == 4 { tags.len } else { 0 };
                if index >= count { fail("nothing to export at", p); }
                for x in exports { if x.name_len == nl && src[x.name..x.name + nl] == src[na..na + nl] { fail("two exports have the same name at", p); } }
                if kind == 2 {
                    let role = view_role(src[na..na + nl]);
                    if role != 0 {
                        if index == 0 { fail("the first memory can't be the host's"); }
                        let v .= views[index - 1];
                        if v.role != 0 && v.role != role { fail("a memory of the host has two roles"); }
                        v.role = role;
                    }
                }
                exports.push(Export { name: na, name_len: nl, kind: kind, index: index });
            } else if id == 9 {
                // Segments with active places, or that only declare functions.
                let flags = u();
                let declared = (flags & 3) == 3;
                if flags > 7 || (flags & 3) == 1 { fail("unsupported element segment"); }
                if !declared && ((flags & 2) != 0 && u() != 0 || lists.len == 0 || lists[0].cell >= 0) { fail("there is no such table at", p); }
                let base = if declared { 0 } else { const_expr(I32) };
                if (flags & 3) != 0 && byte() != (if flags > 3 { 0x70 } else { 0 }) { fail("unsupported element segment"); }
                let n = u();
                if n > end - p { fail("a section is cut off at", p); }
                if !declared && base + n > table.len { fail("an element segment is outside of the table"); }
                for k in n {
                    var f: i64 = -1;
                    if flags < 4 { f = u(); }
                    else {
                        let op = byte();
                        if op == 0xd2 { f = u(); } else if op != 0xd0 || byte() != 0x70 { fail("unsupported constant at", p); }
                        if byte() != 0x0b { fail("unsupported constant at", p); }
                    }
                    if f >= funcs.len { fail("there is no such function at", p); }
                    if !declared { table[base + k] = (f + 1) as! u32; }
                }
            } else if id == 10 {
                let n = u();
                let start = part(n, end);
                bodies.push(Body { start: start, end: p });
            } else if id == 11 {
                let flags = u();
                if flags > 2 { fail("unsupported data segment"); }
                segment_count += 1;
                if flags == 1 { let n = u(); passive.push(Data { start: part(n, end), len: n, dest: 0 }); continue; }
                if (flags == 2 && u() != 0) || !has_memory { fail("there is no such memory at", p); }
                let dest = const_expr(if mem64 { I64 } else { I32 });
                let n = u();
                let all = mem_min << mem_shift;
                if dest < 0 || dest > all || n > all - dest { fail("a data segment is outside of the memory"); }
                add_data(Data { start: part(n, end), len: n, dest: dest });
                passive.push(Data { start: 0, len: 0, dest: 0 });
            } else if id == 13 {
                if byte() != 0 { fail("bad tag at", p); }
                let t = signature();
                if types[t].nr > 0 { fail("a tag has a wrong type at", p); }
                tags.push(Tag { ty: t, cell: new_cells(types[t].np) });
                for i in types[t].np { if tys[types[t].params + i] == V128 { fail("an exception with a v128 is unsupported"); } }
            }
        } }
        if p != end { fail("a section has a wrong size at", p); }
    }
    if bodies.len != defined { fail("wrong number of functions"); }
    if data_count >= 0 && data_count != segment_count { fail("wrong number of data segments"); }
    for v in views { if v.role == 0 { fail("only one memory is supported"); } }
    needs_count = data_count >= 0;
    segment_cell = cells.len;
    for d in passive { cells.push(d.len); }
    for t, i in types {
        var same = i;
        for o, k in types[..i] {
            if o.np == t.np && o.nr == t.nr && strict[o.params..o.params + o.np] == strict[t.params..t.params + t.np] &&
               strict[o.results..o.results + o.nr] == strict[t.results..t.results + t.nr] { same = k; break; }
        }
        canon.push(same);
    }
}
fn view_role(name: const u8[:]) -> i64 {
    if name.len < 13 || (name.len > 13 && name[13] != '_') { return 0; }
    return if name[..13] == "squid:host_ro" { READS } else if name[..13] == "squid:host_rw" { WRITES } else { 0 };
}
fn find_export(name: const u8[:], kind: i64) -> i64 {
    for x in exports { if x.kind == kind && src[x.name..x.name + x.name_len] == name { return x.index; } }
    return -1;
}
