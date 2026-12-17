namespace wcomp;

import std;
import types.error;
import types.types;
import component.validation;
import component.scope;
import component.reader;
import component.sections;

fn is_component_binary(bytes: const u8[:]) -> bool {
    bytes.len >= 8
        && bytes[0] == 0x00 && bytes[1] == 0x61 && bytes[2] == 0x73 && bytes[3] == 0x6D
        && bytes[4] == 0x0D && bytes[5] == 0x00 && bytes[6] == 0x01 && bytes[7] == 0x00
}

fn c_header(r: CompReader&) {
    if r.end-r.base < 8 { fail_at(r, r.base, "component binary shorter than 8-byte header"); return; }
    let bytes = r.data[r.base..r.end];
    if bytes[0] != 0 || bytes[1..4] != "asm" { fail_at(r, r.base, "invalid WebAssembly magic bytes"); return; }
    if !is_component_binary(bytes) {
        var msg: u8[>..] = [];
        msg.append("expected component version/layer [0x0d, 0x00, 0x01, 0x00], got [");
        for i in 4..8 {
            if i != 4 { msg.append(", "); }
            hex_byte(msg, bytes[i]);
        }
        msg.push(']');
        fail_at(r, r.base+4, msg);
        return;
    }
    r.pos += 8;
}

fn c_section_count(c: Component&, tag: u8, n: i64) {
    if tag == 2 { c.core_instance_count += n; }
    if tag == 5 { c.instance_count += n; }
    if tag == 6 { c.alias_count += n; }
    if tag == 7 { c.type_count += n; }
    if tag == 8 { c.canon_count += n; }
    if tag == 10 { c.import_count += n; }
    if tag == 11 { c.export_count += n; }
}

fn c_items(r: CompReader&, c: Component&, tag: u8, top: bool) {
    let count = if tag == 9 { 1 } else { c_count(r) };
    if top { c_section_count(c, tag, count); }
    for i in count {
        if failed(r) { return; }
        let id = c.items.len;
        var it = CompItem { first: c.fields.len, next: id+1, .. };
        if tag == 3 || tag == 7 {
            c.items.push(it);
            c_type(r, c, id, tag == 3, 0);
            continue;
        }
        if tag == 2 || tag == 5 { c_instance(r, c, it, tag == 2); }
        else if tag == 6 { c_alias(r, it); }
        else if tag == 8 { c_canon(r, c, it); }
        else if tag == 9 {
            it.index = c_index(r);
            let n = c_count(r);
            for k in n {
                if failed(r) { return; }
                c.fields.push(CompField { value: c_index(r), .. });
            }
            it.aux = c_index(r);
        } else if tag == 10 {
            it.name = c_name(r, true);
            it.desc = c_desc(r);
        } else if tag == 11 {
            it.name = c_name(r, true);
            it.sort = c_sort(r);
            it.index = c_index(r);
            let opt = c_byte(r);
            if opt > 1 { bad_tag(r, r.pos, "invalid export optional desc tag ", opt); }
            if opt == 1 { it.desc = c_desc(r); }
        }
        it.end = c.fields.len;
        c.items.push(it);
    }
    if r.pos != r.end && !failed(r) {
        var msg: u8[>..] = [];
        format(msg, "trailing ", r.end-r.pos, " byte(s) at end of component section");
        fail_at(r, r.pos, msg);
    }
}

fn section_error(r: CompReader&, start: i64, tag: u8) {
    var msg: u8[>..] = [];
    if tag > 11 {
        format(msg, "unknown component section id ", tag as i64);
        fail_at(r, start, msg);
    } else {
        format(msg, "section count exceeds limit ", r.limits.max_sections);
        fail_at(r, start, msg, wtype::ErrorKind.ResourceLimit);
    }
}

recursive fn c_sections(r: CompReader&, c: Component&, depth: i64) {
    c_limit(r, -1, "component nesting depth", depth, r.limits.max_nesting_depth);
    c_limit(r, -1, "component size", r.end-r.base, r.limits.max_component_bytes);
    c_header(r);
    var seen_start = false;
    var count: i64 = 0;
    while !failed(r) && r.pos < r.end {
        if count >= r.limits.max_sections { section_error(r, r.pos, 0); return; }
        count += 1;
        let pos = r.pos;
        let tag = c_byte(r);
        let size = c_index(r);
        let span = c_take(r, size);
        if failed(r) { return; }
        if tag > 11 { section_error(r, pos, tag); return; }
        let id = c.sections.len;
        var sec = CompSection { id: tag, span: span, first: c.items.len, .. };
        c.sections.push(sec);
        let end = r.end;
        r.pos = span.start;
        r.end = span.end;
        if tag == 0 { sec.name = c_name(r); }
        else if tag == 1 {
            if depth == 0 { c.core_modules.push(span); }
        } else if tag == 4 {
            let outer = r.base;
            r.base = span.start;
            c_sections(r, c, depth+1);
            r.base = outer;
        } else {
            if tag == 9 {
                if seen_start { fail_at(r, pos, "component may contain at most one start section", wtype::ErrorKind.Validation); return; }
                seen_start = true;
            }
            c_items(r, c, tag, depth == 0);
        }
        sec.next = c.sections.len;
        sec.end = c.items.len;
        c.sections[id] = sec;
        r.pos = span.end;
        r.end = end;
    }
    if depth == 0 { c.section_count = count; }
}

fn clear_component(c: Component&) {
    c.sections.clear();
    c.bytes.clear();
    c.items.clear();
    c.fields.clear();
    c.core_modules.clear();
    c.module_resources.clear();
    c.section_count = 0;
    c.import_count = 0;
    c.export_count = 0;
    c.canon_count = 0;
    c.alias_count = 0;
    c.type_count = 0;
    c.instance_count = 0;
    c.core_instance_count = 0;
}

fn decode_component(bytes: const u8[:], c: Component&, limits: ComponentLimits = ComponentLimits {}) -> wtype::Error {
    clear_component(c);
    var r = CompReader { data: bytes, end: bytes.len, limits: limits, .. };
    c_sections(r, c, 0);
    if failed(r) { clear_component(c); }
    else { c.bytes.append(bytes); }
    return r.err;
}

fn decode_and_validate(bytes: const u8[:], c: Component&, limits: ComponentLimits = ComponentLimits {}) -> wtype::Error {
    let err = decode_component(bytes, c, limits);
    if !wtype::err_is_ok(err) { return err; }
    var v = CompState {};
    let validated = validate_with_state(c,limits,v);
    if wtype::err_is_ok(validated) { c.module_resources.append(v.module_resources); }
    return validated;
}
