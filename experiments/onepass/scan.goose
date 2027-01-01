// The first pass over a body. It checks that the code is valid, so that the
// passes after it can rely on that, and finds what each loop changes, so that
// values can move out of loops at once.
import std;
import wasm;

struct Touch { variable: u32, before: u32, was: u32 = 0, sets: u8 = 0 }
const UP: i64 = 1; const DOWN: i64 = 2; const ANYHOW: i64 = 4; // how a loop sets a variable
struct Scan { depth: i64, touched: i64, loop_no: i64 }

var local_var: u32[>..] = [];
var local_ty: u8[>..] = [];
var nlocals: i64 = 0; // variables of locals. Globals and the memory size follow
var nvars: i64 = 0;
var touches: Touch[>..] = [];
var listed: u32[>..] = []; // the innermost frame that lists the variable
var scans: Scan[>..] = [];
var set_start: u32[>..] = []; var set_len: u32[>..] = []; var set_flags: u8[>..] = [];
var sets: u32[>..] = []; // a variable, and how it is set in the upper bits
var touch_of: u32[>..] = [];

// What an instruction without immediates takes from the stack, the last one
// first, and what it gives: four bits for each type. For loads and stores, the
// type of the value and the largest alignment.
var sig: u16[256] = [0; 256];
fn sigs(from: i64, to: i64, a: i64, b: i64, r: i64) { for i in from..to { sig[i] = (a | (b << 4) | (r << 8)) as! u16; } }
fn init_sigs() {
    sigs(0x45, 0x46, I32, 0, I32); sigs(0x46, 0x50, I32, I32, I32); sigs(0x50, 0x51, I64, 0, I32); sigs(0x51, 0x5b, I64, I64, I32);
    sigs(0x5b, 0x61, F32, F32, I32); sigs(0x61, 0x67, F64, F64, I32);
    sigs(0x67, 0x6a, I32, 0, I32); sigs(0x6a, 0x79, I32, I32, I32); sigs(0x79, 0x7c, I64, 0, I64); sigs(0x7c, 0x8b, I64, I64, I64);
    sigs(0x8b, 0x92, F32, 0, F32); sigs(0x92, 0x99, F32, F32, F32); sigs(0x99, 0xa0, F64, 0, F64); sigs(0xa0, 0xa7, F64, F64, F64);
    // The conversions, from 0xa7 on: operand and result.
    let k: u8[60] = [2, 1, 3, 1, 3, 1, 4, 1, 4, 1, 1, 2, 1, 2, 3, 2, 3, 2, 4, 2, 4, 2, 1, 3, 1, 3, 2, 3, 2, 3, 4, 3,
        1, 4, 1, 4, 2, 4, 2, 4, 3, 4, 3, 1, 4, 2, 1, 3, 2, 4, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2];
    for i in 30 { sigs(0xa7 + i, 0xa8 + i, k[i * 2], 0, k[i * 2 + 1]); }
    let m: u8[46] = [1, 2, 2, 3, 3, 2, 4, 3, 1, 0, 1, 0, 1, 1, 1, 1, 2, 0, 2, 0, 2, 1, 2, 1, 2, 2, 2, 2,
        1, 2, 2, 3, 3, 2, 4, 3, 1, 0, 1, 1, 2, 0, 2, 1, 2, 2];
    for i in 23 { sigs(0x28 + i, 0x29 + i, m[i * 2], m[i * 2 + 1], 0); }
}

// Jumps over what follows an instruction in code that was checked.
fn skip_memarg() { if u() >= 64 { skip_leb(); } skip_leb(); }
fn skip_immediate(op: i64) {
    if op >= 0x45 && op <= 0xc4 { return; }
    if op >= 0x28 && op <= 0x3e { skip_memarg(); }
    else if op == 0x11 { skip_leb(); skip_leb(); }
    else if (op >= 0x02 && op <= 0x04) || op == 0x0c || op == 0x0d || op == 0x10 || op == 0x12 || (op >= 0x20 && op <= 0x42) || op == 0xd0 { skip_leb(); }
    else if op == 0x0e { for _ in u() + 1 { skip_leb(); } }
    else if op == 0x1c { p += 2; }
    else if op == 0x43 { p += 4; }
    else if op == 0x44 { p += 8; }
    else if op == 0x08 || op == 0x13 { skip_leb(); if op == 0x13 { skip_leb(); } }
    else if op == 0x1f { skip_leb(); for _ in u() { if byte() == 0 { skip_leb(); } skip_leb(); } }
    else if op == 0xfc { let k = u(); if k == 8 || k == 9 { skip_leb(); } p += if k == 10 { 2 } else if k == 8 || k == 11 { 1 } else { 0 }; }
    else if op == 0xfd {
        let k = u();
        if k <= 11 || (k >= 84 && k <= 93) { skip_memarg(); }
        if k == 12 || k == 13 { p += 16; }
        if (k >= 21 && k <= 34) || (k >= 84 && k <= 91) { p += 1; }
    }
}

struct Label { op: u8, loose: bool, floor: u32, params: u32, np: u32, results: u32, nr: u32 }
var labels: Label[>..] = [];
var on: u8[>..] = [];  // the types of the values on the stack. 0 can be any
var floor: i64 = 0;    // where the values of the innermost block start
var loose = false;     // whether code here never runs, so that more values can be taken

fn bad(a: const u8[:]) { fail(a, p); }
inline fn take(want: i64) {
    if on.len > floor && on[on.len - 1] == want { on.pop_n(1); } else { take_other(want); }
}
fn take_other(want: i64) {
    if on.len == floor { if !loose { bad("a value is missing at"); } return; }
    if on[on.len - 1] != 0 { bad("a value has the wrong type at"); }
    on.pop_n(1);
}
fn take_any() -> i64 {
    if on.len == floor { if !loose { bad("a value is missing at"); } return 0; }
    let t = on[on.len - 1];
    on.pop_n(1);
    return t;
}
inline fn give(t: i64) { on.push(t as! u8); }
fn take_all(from: i64, n: i64) { for i in n { take(strict[from + n - 1 - i]); } }
fn give_all(from: i64, n: i64) { for i in n { on.push(strict[from + i]); } }
fn unreachable() { on.resize(floor, 0); loose = true; }
fn address() -> i64 { if !has_memory { bad("there is no memory at"); } return if mem64 { I64 } else { I32 }; }
// The immediates of a load or store. Gives the type of the address.
fn memarg(most: i64, writes: bool) -> i64 {
    var align = u();
    var k: i64 = 0;
    if align >= 64 { align -= 64; k = u(); }
    if align > most { bad("an alignment is too large at"); }
    let a = memory_type(k, writes);
    if a == I64 { let _ = u64_leb(); } else { let _ = u(); }
    return a;
}
fn memory_type(k: i64, writes: bool) -> i64 {
    let a = address();
    if k == 0 { return a; }
    if k > views.len { bad("there is no such memory at"); }
    if writes && views[k - 1].role == READS { bad("this memory of the host is only for reading, at"); }
    return I32;
}
fn zero() { if byte() != 0 { bad("only one memory and one table are supported at"); } }
fn has_functions() -> bool { return lists.len > 0 && lists[0].cell < 0; }

fn open_label(op: i64) {
    var x = Label { op: op as! u8, loose: loose, floor: 0, params: 0, np: 0, results: 0, nr: 0 };
    let t = sleb(33);
    if t >= 0 {
        if t >= types.len { bad("there is no such type at"); }
        let y = types[t];
        x.params = y.params as! u32; x.np = y.np as! u32; x.results = y.results as! u32; x.nr = y.nr as! u32;
    } else if t != -64 { x.results = (val_type(if t > -64 { t & 127 } else { 0 }) - 1) as! u32; x.nr = 1; }
    take_all(x.params, x.np);
    x.floor = floor as! u32;
    floor = on.len; loose = false;
    labels.push(x);
    give_all(x.params, x.np);
}
// Ends the values of a block and gives its results.
fn close_label() {
    let x = labels[labels.len - 1];
    take_all(x.results, x.nr);
    if on.len != floor { bad("a block leaves too many values at"); }
    if x.op == 0x04 && strict[x.params..x.params + x.np] != strict[x.results..x.results + x.nr] { bad("an if without an else changes its values at"); }
    labels.pop_n(1);
    floor = x.floor; loose = x.loose;
    give_all(x.results, x.nr);
}
// The types that a jump to a label takes along.
fn label_types(d: i64) -> i64, i64 {
    if d >= labels.len { bad("there is no such label at"); }
    let x = labels[labels.len - 1 - d];
    return if x.op == 0x03 { x.params } else { x.results }, if x.op == 0x03 { x.np } else { x.nr };
}
fn check_table() {
    let n = u();
    if n > src.len - p { bad("a jump table is too long at"); }
    take(I32);
    var first: i64 = -1;
    for _ in n + 1 {
        let from, k = label_types(u());
        if first < 0 { first = k; }
        if k != first { bad("labels of a jump table take different values at"); }
        // The values stay for the next label.
        for i in k {
            let at = on.len - 1 - i;
            if at < floor { if !loose { bad("a value is missing at"); } break; }
            if on[at] != 0 && on[at] != strict[from + k - 1 - i] { bad("a value has the wrong type at"); }
        }
    }
    unreachable();
}
fn check_call(ty: i64, last: bool) {
    let t = types[ty];
    take_all(t.params, t.np);
    if !last { give_all(t.results, t.nr); return; }
    let r = labels[0];
    if strict[t.results..t.results + t.nr] != strict[r.results..r.results + r.nr] { bad("a last call gives the wrong results at"); }
    unreachable();
}
fn check_misc() {
    let op = u();
    if op <= 7 { take(if (op & 2) == 0 { F32 } else { F64 }); give(if op < 4 { I32 } else { I64 }); return; }
    if op == 8 || op == 9 {
        if !needs_count || u() >= passive.len { bad("there is no such data segment at"); }
        if op == 9 { return; }
    }
    else if op != 10 && op != 11 { fail("unsupported instruction 0xfc", op); }
    let a = if op == 8 { zero(); address() } else { memory_type(u(), true) };
    let b = if op == 10 { memory_type(u(), false) } else { I32 };
    take(if op == 8 || (op == 10 && a != b) { I32 } else { a }); take(b); take(a);
}
// What each vector instruction takes: l an address, s an address and a vector,
// p a number for all lanes, x a lane or what it is loaded or stored with, k and
// m bytes that follow, u b c one to three vectors, h a vector and a count, t a
// vector for an i32.
let KINDS = "lllllllllllskmbppppppxxxxxxxxxxxxxxbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbubbbbctxxxxxxxxlluuuuuttbbuuuuhhhbbbbbbuubbbbubuuuuuubttbbuuuuhhhbbbbbbubbbbb.bbbbbuu.tt..uuuuhhhb..b...bbbbbb.bbbbuu.tt..uuuuhhhb..b...bbbbbbbbbbbuu.ubbbbbbbbuu.ubbbbbbbbuuuuuuuu";
// The type and the size of the lanes that single numbers go to or come from.
fn lane_type(op: i64) -> i64, i64 {
    if op >= 84 { return V128, 8 << ((op - 84) & 3); }
    let k = if op <= 20 { op - 15 } else if op <= 26 { (op - 21) / 3 } else { (op - 27) / 2 + 2 };
    let types: i64[6] = [I32, I32, I32, I64, F32, F64]; let sizes: i64[6] = [8, 16, 32, 64, 32, 64];
    return types[k], sizes[k];
}
fn replaces(op: i64) -> bool { return op == 23 || op == 26 || (op >= 28 && (op & 1) == 0); }
var whole: bool = false; // a v128 is one value, because the function computes with some
fn check_vector() {
    let op = u();
    if op != 0 && !(op == 11 || op == 12 || op == 18 || op == 29 || op == 30 || op == 92 || op == 93) { whole = true; }
    let kind: i64 = if op < 256 { KINDS[op] } else { '.' };
    if kind == '.' { fail("unsupported vector instruction", op); }
    if kind == 'l' {
        let most: i64[11] = [4, 3, 3, 3, 3, 3, 3, 0, 1, 2, 3];
        take(memarg(if op > 90 { op - 90 } else { most[op] }, false)); give(V128);
    }
    else if kind == 's' { let a = memarg(4, true); take(V128); take(a); }
    else if kind == 'k' { p += 16; give(V128); }
    else if kind == 'p' { let ty, _ = lane_type(op); take(ty); give(V128); }
    else if kind == 'x' {
        let ty, bits = lane_type(op);
        let a = if ty == V128 { memarg((op - 84) & 3, op >= 88) } else { 0 };
        if byte() >= 128 / bits { bad("there is no such lane at"); }
        if ty != V128 && replaces(op) { take(ty); }
        take(V128);
        if ty == V128 { take(a); }
        if op < 88 { give(if replaces(op) || ty == V128 { V128 } else { ty }); }
    }
    else {
        if kind == 'm' { for _ in 16 { if byte() >= 32 { bad("there is no such lane at"); } } }
        if kind == 'h' { take(I32); }
        if kind == 'c' { take(V128); }
        if kind == 'c' || kind == 'b' || kind == 'm' { take(V128); }
        take(V128); give(if kind == 't' { I32 } else { V128 });
    }
}
fn tag() -> FType { let t = u(); if t >= tags.len { bad("there is no such tag at"); } return types[tags[t].ty]; }
fn local(x: i64) -> i64 { if x >= local_ty.len { bad("there is no such local at"); } return local_ty[x]; }

fn touch(v: i64, how: i64) {
    let s = scans.len as! u32;
    if listed[v] != s {
        touches.push(Touch { variable: v as! u32, before: listed[v], was: touch_of[v] });
        listed[v] = s; touch_of[v] = (touches.len - 1) as! u32;
    }
    touches[touch_of[v]].sets |= how as! u8;
}
fn start_loop() {
    scans.push(Scan { depth: labels.len, touched: touches.len, loop_no: set_start.len });
    set_start.push(0); set_len.push(0); set_flags.push(0);
}
// Lists what the loop sets, which the loop around it then sets too.
fn end_loop() {
    let s = scans[scans.len - 1];
    let n = scans.len;
    set_start[s.loop_no] = sets.len as! u32;
    var keep = s.touched;
    for i in s.touched..touches.len {
        let t = touches[i];
        sets.push(t.variable | ((t.sets as u32) << 28));
        touch_of[t.variable] = t.was;
        if n > 1 && t.before != n - 1 { touches[keep] = t; touch_of[t.variable] = keep as! u32; keep += 1; listed[t.variable] = (n - 1) as! u32; }
        else { listed[t.variable] = t.before; if n > 1 { touches[t.was].sets |= t.sets; } }
    }
    touches.resize(keep, Touch { variable: 0, before: 0 });
    set_len[s.loop_no] = (sets.len - set_start[s.loop_no]) as! u32;
    scans.pop_n(1);
    if n > 1 { set_flags[scans[n - 2].loop_no] |= set_flags[s.loop_no]; }
}
// Loops that call have flag 2, loops that write to memory flag 1.
fn flag(how: i64) { if scans.len > 0 { set_flags[scans[scans.len - 1].loop_no] |= how as! u8; } }

fn scan(t: FType, end: i64) {
    let start = p;
    set_start.clear(); set_len.clear(); set_flags.clear(); sets.clear(); scans.clear(); touches.clear();
    listed.clear(); listed.resize(nvars, 0); touch_of.clear(); touch_of.resize(nvars, 0);
    labels.clear(); on.clear(); floor = 0; loose = false; whole = false;
    labels.push(Label { op: 0x02, loose: false, floor: 0, params: 0, np: 0, results: t.results as! u32, nr: t.nr as! u32 });
    var from: i64 = -1; var step: i64 = 0; var count: i64 = 0; // local.get from, i64.const step, i64.add
    while labels.len > 0 {
        if p >= end { bad("a function is cut off at"); }
        let op = byte();
        if op == 0x20 { from = u(); count = 1; give(local(from)); continue; }
        if op == 0x42 { step = sleb(64); count = if count == 1 { 2 } else { 0 }; give(I64); continue; }
        if op == 0x21 || op == 0x22 {
            let x = u();
            let ty = local(x);
            take(ty);
            if op == 0x22 { give(ty); }
            if scans.len > 0 {
                // Even at one step a cycle it takes years to count to 2^63.
                let how = if count == 3 && x == from && step >= -16 && step <= 16 { if step >= 0 { UP } else { DOWN } } else { ANYHOW };
                touch(local_var[x], how);
                if ty == V128 { touch(local_var[x] + 1, how); }
            }
            count = 0;
            continue;
        }
        let s: i64 = sig[op];
        if op >= 0x45 && s != 0 {
            if (op == 0x7c || op == 0x7d) && count == 2 { if op == 0x7d { step = 0 - step; } count = 3; } else { count = 0; }
            take(s & 15);
            if (s & 0xf0) != 0 { take((s >> 4) & 15); }
            give(s >> 8);
            continue;
        }
        count = 0;
        if s != 0 {
            let a = memarg(s >> 4, op >= 0x36);
            if op < 0x36 { take(a); give(s & 15); } else { take(s & 15); take(a); flag(1); }
        }
        else if op == 0x41 { let _ = sleb(32); give(I32); }
        else if op == 0x0b {
            if scans.len > 0 && scans[scans.len - 1].depth == labels.len { end_loop(); }
            close_label();
        }
        else if op == 0x0d { let r, n = label_types(u()); take(I32); take_all(r, n); give_all(r, n); }
        else if op == 0x0c { let r, n = label_types(u()); take_all(r, n); unreachable(); }
        else if op == 0x02 { open_label(op); }
        else if op == 0x03 { open_label(op); start_loop(); }
        else if op == 0x04 { take(I32); open_label(op); }
        else if op == 0x05 {
            let x .= labels[labels.len - 1];
            if x.op != 0x04 { bad("an else has no if at"); }
            take_all(x.results, x.nr);
            if on.len != floor { bad("a block leaves too many values at"); }
            x.op = 0x05;
            loose = false;
            give_all(x.params, x.np);
        }
        else if op == 0x10 || op == 0x12 {
            let f = u();
            if f >= funcs.len { bad("there is no such function at"); }
            check_call(funcs[f], op == 0x12); flag(3);
        }
        else if op == 0x11 {
            let ty = u();
            if ty >= types.len { bad("there is no such type at"); }
            if !has_functions() { bad("there is no table at"); }
            zero();
            take(I32); check_call(ty, false); flag(3);
        }
        else if op == 0x13 {
            let ty = u();
            if ty >= types.len { bad("there is no such type at"); }
            if !has_functions() { bad("there is no table at"); }
            zero();
            take(I32); check_call(ty, true); flag(3);
        }
        else if op == 0x08 {
            let t = tag();
            take_all(t.params, t.np); unreachable();
        }
        else if op == 0x1f {
            open_label(op);
            // Where an exception goes. Those labels are outside of this one.
            for _ in u() {
                let kind = byte();
                if kind != 0 && kind != 2 { fail("unsupported catch at", p); }
                let t = if kind == 0 { tag() } else { FType { params: 0, np: 0, results: 0, nr: 0 } };
                let r, n = label_types(u() + 1);
                if strict[t.params..t.params + t.np] != strict[r..r + n] { bad("a label takes other values than an exception carries at"); }
            }
        }
        else if op == 0x0f { let r = labels[0]; take_all(r.results, r.nr); unreachable(); }
        else if op == 0x0e { check_table(); }
        else if op == 0x00 { unreachable(); }
        else if op == 0x01 {}
        else if op == 0x1a { let _ = take_any(); }
        else if op == 0x1b { take(I32); let y = take_any(); let x = take_any(); if x == REF || y == REF || (x != 0 && y != 0 && x != y) { bad("a value has the wrong type at"); } give(max(x, y)); }
        else if op == 0x1c {
            if u() != 1 { bad("a select must have one type at"); }
            let ty = val_type(byte());
            take(I32); take(ty); take(ty); give(ty);
        }
        else if op == 0x23 || op == 0x24 {
            let k = u();
            if k >= global_at.len { bad("there is no such global at"); }
            let g: i64 = global_at[k];
            if op == 0x23 { give(global_type(g)); }
            else {
                if !globals[g].mutable { bad("a constant global is set at"); }
                take(global_type(g));
                if scans.len > 0 { touch(nlocals + g, ANYHOW); if globals[g].wide { touch(nlocals + g + 1, ANYHOW); } }
            }
        }
        else if op == 0x43 { p += 4; give(F32); }
        else if op == 0x44 { p += 8; give(F64); }
        else if op == 0x3f { give(memory_type(u(), false)); }
        else if op == 0x25 || op == 0x26 {
            let k = u();
            if k >= lists.len || lists[k].cell < 0 { fail("unsupported table instruction at", p); }
            if op == 0x26 { take(REF); }
            take(I32); flag(1);
            if op == 0x25 { give(REF); }
        }
        else if op == 0xd0 { if byte() != 0x6f { fail("unsupported reference at", p); } give(REF); }
        else if op == 0xd1 { take(REF); give(I32); }
        else if op == 0x40 { let a = address(); zero(); take(a); give(a); if scans.len > 0 { touch(nvars - 1, ANYHOW); } }
        else if op == 0xfc { check_misc(); flag(1); }
        else if op == 0xfd { check_vector(); flag(1); }
        else { p -= 1; fail("unsupported instruction", op); }
    }
    if p != end { bad("a function has a wrong size at"); }
    p = start;
}
