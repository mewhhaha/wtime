// Reads the sections of a module. Function bodies stay bytes until a worker
// compiles them.
import std;
import asm;

const I32: i64 = 1; const I64: i64 = 2; const F32: i64 = 3; const F64: i64 = 4; const V128: i64 = 5;

struct FType { params: i64, np: i64, results: i64, nr: i64 }
struct Import { mod: i64, mod_len: i64, name: i64, name_len: i64, ty: i64 }
struct Global { ty: i64, mutable: bool, value: i64, high: i64, func: bool }
struct Export { name: i64, name_len: i64, kind: i64, index: i64 }
struct Data { start: i64, len: i64, dest: i64 }
struct Body { start: i64, end: i64 }

var src: u8[>..] = [];
var p: i64 = 0; // the read position, in sections and in bodies
var types: FType[>..] = [];
var tys: u8[>..] = [];
var imports: Import[>..] = [];
var funcs: u32[>..] = []; // the type of each function, imports first
var bodies: Body[>..] = [];
var globals: Global[>..] = [];
var exports: Export[>..] = [];
var datas: Data[>..] = [];
var table: u32[>..] = []; // function + 1
var mem_min: i64 = 0; var mem_max: i64 = 0; var mem64 = false; var mem_shift: i64 = 16;
var start_fn: i64 = -1;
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
fn leb_more(first: i64) -> i64 {
    var v = first & 127;
    var s: i64 = 7;
    while true {
        let b = byte();
        v |= (b & 127) << s;
        s += 7;
        if b < 128 { break; }
        if s > 63 { fail("bad number at", p); }
    }
    return v;
}
inline fn u() -> i64 { let b = byte(); return if b < 128 { b } else { leb_more(b) }; }
fn sleb_more(first: i64) -> i64 {
    var v = first & 127;
    var s: i64 = 7;
    while true {
        let b = byte();
        v |= (b & 127) << s;
        s += 7;
        if b < 128 { if s < 64 && (b & 64) != 0 { v |= (-1) << s; } break; }
        if s > 63 { fail("bad number at", p); }
    }
    return v;
}
inline fn sleb() -> i64 { let b = byte(); return if b < 128 { (b << 57) >> 57 } else { sleb_more(b) }; }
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
    if b == 0x70 { return I64; }
    fail("unsupported value type", b);
    return 0;
}

// A constant expression: its value, the upper half of a v128, and whether the
// value is a function.
fn const_expr() -> i64, i64, bool {
    var v: i64 = 0; var high: i64 = 0; var func = false;
    while true {
        let op = byte();
        if op == 0x0b { break; }
        if op == 0x41 { v = sleb() & 0xffffffff; }
        else if op == 0x42 { v = sleb(); }
        else if op == 0x43 { v = fixed(4); }
        else if op == 0x44 { v = fixed(8); }
        else if op == 0x23 { let g = globals[u()]; v = g.value; high = g.high; func = g.func; }
        else if op == 0xd0 { skip_leb(); v = 0; }
        else if op == 0xd2 { v = u(); func = true; }
        else if op == 0xfd { if u() != 12 { fail("unsupported constant at", p); } v = fixed(8); high = fixed(8); }
        else { fail("unsupported constant at", p); }
    }
    return v, high, func;
}

fn limits() -> i64, i64, i64, i64 {
    let flags = u();
    let lo = u();
    let hi = if (flags & 1) != 0 { u() } else { -1 };
    let shift = if (flags & 8) != 0 { u() } else { 16 };
    if (flags & 2) != 0 { fail("shared memories are unsupported"); }
    return flags, lo, hi, shift;
}
fn memory() {
    if mem_max != 0 { fail("only one memory is supported"); }
    let flags, lo, hi, shift = limits();
    mem64 = (flags & 4) != 0;
    mem_shift = shift;
    let top = if mem64 { (1 << 40) >> shift } else { (1 << 32) >> shift };
    mem_min = lo;
    mem_max = if hi < 0 || hi > top { top } else { hi };
}

fn read_module() {
    if src.len < 8 || src[0] != 0 || src[1] != 'a' || src[2] != 's' || src[3] != 'm' { fail("not a Wasm module"); }
    for t in 1..6 { tys.push(t as! u8); } // for blocks with a single result
    p = 8;
    while p < src.len {
        let id = byte();
        let size = u();
        let end = p + size;
        if end > src.len { fail("section is cut off at", p); }
        if id == 0 { p = end; continue; }
        if id == 8 { start_fn = u(); continue; }
        if id == 12 { p = end; continue; }
        for i in u() {
            if id == 1 {
                if byte() != 0x60 { fail("unsupported type at", p); }
                let a = tys.len;
                let np = u();
                for _ in np { tys.push(val_type(byte()) as! u8); }
                let r = tys.len;
                let nr = u();
                for _ in nr { tys.push(val_type(byte()) as! u8); }
                types.push(FType { params: a, np: np, results: r, nr: nr });
            } else if id == 2 {
                let ml = u(); let ma = p; p += ml;
                let nl = u(); let na = p; p += nl;
                if byte() != 0 { fail("only functions can be imported"); }
                let t = u();
                imports.push(Import { mod: ma, mod_len: ml, name: na, name_len: nl, ty: t });
                funcs.push(t as! u32);
            } else if id == 3 { funcs.push(u() as! u32); }
            else if id == 4 {
                if byte() != 0x70 { fail("unsupported table"); }
                let _, lo, _, _ = limits();
                if i > 0 { fail("only one table is supported"); }
                table.resize(lo, 0);
            } else if id == 5 { memory(); }
            else if id == 6 {
                let ty = val_type(byte());
                let mutable = byte() == 1;
                let v, high, func = const_expr();
                globals.push(Global { ty: ty, mutable: mutable, value: v, high: high, func: func });
            } else if id == 7 {
                let nl = u(); let na = p; p += nl;
                let kind = byte();
                exports.push(Export { name: na, name_len: nl, kind: kind, index: u() });
            } else if id == 9 {
                if u() != 0 { fail("unsupported element segment"); }
                let base, _, _ = const_expr();
                for k in u() { table[base + k] = (u() + 1) as! u32; }
            } else if id == 10 {
                let n = u();
                bodies.push(Body { start: p, end: p + n });
                p += n;
            } else if id == 11 {
                let mode = u();
                if mode != 0 { fail("unsupported data segment"); }
                let dest, _, _ = const_expr();
                let n = u();
                datas.push(Data { start: p, len: n, dest: dest });
                p += n;
            } else { fail("unknown section", id); }
        }
        if p != end { fail("section has a wrong size at", p); }
    }
    for t, i in types {
        var same = i;
        for o, k in types[..i] {
            if o.np == t.np && o.nr == t.nr && tys[o.params..o.params + o.np] == tys[t.params..t.params + t.np] &&
               tys[o.results..o.results + o.nr] == tys[t.results..t.results + t.nr] { same = k; break; }
        }
        canon.push(same);
    }
}
fn find_export(name: const u8[:], kind: i64) -> i64 {
    for x in exports { if x.kind == kind && src[x.name..x.name + x.name_len] == name { return x.index; } }
    return -1;
}
