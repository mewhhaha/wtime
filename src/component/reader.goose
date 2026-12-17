namespace wcomp;

import std;
import types.error;
import types.types;
import decode.reader;

struct ComponentLimits {
    max_nesting_depth: i64 = 16,
    max_sections: i64 = 4096,
    max_items_per_section: i64 = 100000,
    max_string_bytes: i64 = 16777216,
    max_list_elements: i64 = 1000000,
    max_component_bytes: i64 = 67108864,
    max_type_depth: i64 = 64,
    max_resource_handles: i64 = 65536,
}

// All spans index the original binary. Offsets in diagnostics are relative
// to the enclosing component, including when it is nested.
struct CompReader {
    data: const u8[:],
    pos: i64 = 0,
    end: i64,
    base: i64 = 0,
    limits: ComponentLimits,
    err: wtype::Error = wtype::Error {},
}

fn failed(r: const CompReader&) -> bool { return !wtype::err_is_ok(r.err); }

fn fail_at(r: CompReader&, pos: i64, msg: const u8[:], kind: wtype::ErrorKind = wtype::ErrorKind.Decode) {
    if failed(r) { return; }
    if pos < 0 { r.err = wtype::err_new(kind, msg); }
    else { r.err = wtype::err_at(kind, msg, pos-r.base); }
}

fn hex_byte(msg: u8[>..]&, b: u8) {
    let digits = "0123456789abcdef";
    msg.append("0x");
    msg.push(digits[b >> 4]);
    msg.push(digits[b & 15]);
}

fn bad_tag(r: CompReader&, pos: i64, prefix: const u8[:], b: u8) {
    var msg: u8[>..] = [];
    msg.append(prefix);
    hex_byte(msg, b);
    fail_at(r, pos, msg);
}

fn c_byte(r: CompReader&) -> u8 {
    if failed(r) { return 0; }
    if r.pos >= r.end { fail_at(r, r.pos, "unexpected end of component binary"); return 0; }
    let b = r.data[r.pos];
    r.pos += 1;
    return b;
}

fn c_take(r: CompReader&, size: i64) -> wtype::Span {
    if size > r.end-r.pos { fail_at(r, r.pos, "unexpected end of component binary"); }
    if failed(r) { return wtype::Span {}; }
    let start = r.pos;
    r.pos += size;
    return wtype::Span { start: start, end: r.pos };
}

fn c_unsigned(r: CompReader&, wide: bool) -> u64 {
    let start = r.pos;
    var n: u64 = 0;
    for i in 10 {
        let b = c_byte(r);
        if !wide && i == 4 && b >= 16 { fail_at(r, start, "u32 LEB128 overflow"); return 0; }
        if i == 9 && b >= 2 { fail_at(r, start, "u64 LEB128 overflow"); return 0; }
        n |= ((b & 127) as u64) << ((i*7) as u64);
        if b < 128 { break; }
    }
    return n;
}

fn c_index(r: CompReader&) -> i64 { return c_unsigned(r, false) as i64; }

fn c_limit(r: CompReader&, start: i64, label: const u8[:], n: i64, bound: i64) {
    if n <= bound { return; }
    var msg: u8[>..] = [];
    format(msg, label, " ", n, " exceeds limit ", bound);
    fail_at(r, start, msg, wtype::ErrorKind.ResourceLimit);
}

fn c_count(r: CompReader&) -> i64 {
    let start = r.pos;
    let n = c_index(r);
    c_limit(r, start, "vector length", n, r.limits.max_items_per_section);
    return if failed(r) { 0 } else { n };
}

struct CompName {
    span: wtype::Span = wtype::Span {},
    qualified: bool = false,
}

fn c_name(r: CompReader&, external: bool = false) -> CompName {
    var tag: u8 = 0;
    if external {
        tag = c_byte(r);
        if tag > 1 { bad_tag(r, r.pos-1, "invalid externname discriminator ", tag); }
    }
    let start = r.pos;
    let n = c_index(r);
    c_limit(r, start, "string length", n, r.limits.max_string_bytes);
    let span = c_take(r, n);
    if !wdec::is_valid_utf8(r.data[span.start..span.end]) { fail_at(r, start, "invalid UTF-8 string in component"); }
    return CompName { span: span, qualified: tag == 1 };
}

// Type indices are nonnegative. Primitive types keep their signed s33
// encoding. The absent optional type has a distinct representation.
let NO_VALUE: i64 = -128;

fn primitive_opcode(b: u8) -> bool { return b == 0x64 || (b >= 0x73 && b <= 0x7f); }

fn c_value(r: CompReader&) -> i64 {
    let start = r.pos;
    var n: i64 = 0;
    for i in 5 {
        let b = c_byte(r);
        if i == 4 {
            if b >= 128 { fail_at(r, start, "s33 LEB128 overflow"); }
            if b >= 16 { fail_at(r, start, "s33 LEB128 non-canonical sign bits"); }
        }
        n |= ((b & 127) as i64) << (i*7);
        if b < 128 {
            if (b & 64) != 0 { n -= 1 << (i*7+7); }
            if n < 0 && !primitive_opcode((n & 127) as u8) { bad_tag(r, start, "invalid primitive valtype opcode ", (n & 127) as u8); }
            return n;
        }
    }
    return NO_VALUE;
}

fn c_optional(r: CompReader&) -> i64 {
    let tag = c_byte(r);
    if tag == 1 { return c_value(r); }
    if tag != 0 { bad_tag(r, r.pos-1, "invalid option(valtype) tag ", tag); }
    return NO_VALUE;
}

fn c_core_value(r: CompReader&) -> u8 {
    let b = c_byte(r);
    if (b < 0x7b || b > 0x7f) && b != 0x70 && b != 0x6f { bad_tag(r, r.pos-1, "unsupported core valtype ", b); }
    return b;
}

// Core sorts have the high bit set, leaving 1..5 to component sorts.
let CORE_FUNC: u8 = 0x80;
let CORE_TABLE: u8 = 0x81;
let CORE_MEMORY: u8 = 0x82;
let CORE_GLOBAL: u8 = 0x83;
let CORE_TYPE: u8 = 0x90;
let CORE_MODULE: u8 = 0x91;
let CORE_INSTANCE: u8 = 0x92;

fn c_sort(r: CompReader&, core: bool = false) -> u8 {
    if !core {
        let b = c_byte(r);
        if b > 5 { bad_tag(r, r.pos-1, "invalid sort ", b); }
        if b > 0 { return b; }
    }
    let b = c_byte(r);
    if b > 3 && (b < 16 || b > 18) { bad_tag(r, r.pos-1, "invalid core sort ", b); }
    return b | 128;
}
