namespace wcomp;

import std;
import component.reader;
import component.sections;

fn emit_unsigned(out: u8[>..]&, value: u64) {
    var n = value;
    while n >= 128 {
        out.push(((n & 127) as u8) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn emit_index(out: u8[>..]&, index: i64) {
    emit_unsigned(out, index as u64);
}

fn emit_value(out: u8[>..]&, value: i64) {
    if value < 0 { out.push((value & 127) as u8); return; }
    var n = value;
    while n >= 64 {
        out.push(((n & 127) as u8) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn emit_opt_index(out: u8[>..]&, index: i64) {
    if index < 0 { out.push(0); }
    else { out.push(1); emit_index(out, index); }
}

fn emit_name(c: const Component&, out: u8[>..]&, name: CompName, external: bool = false) {
    if external { out.push(if name.qualified { 1 } else { 0 }); }
    let text = comp_name(c, name);
    emit_index(out, text.len);
    out.append(text);
}

fn emit_sort(out: u8[>..]&, sort: u8) {
    if sort >= 128 { out.push(0); }
    out.push(sort & 127);
}

fn emit_alias(c: const Component&, out: u8[>..]&, it: CompItem) {
    emit_sort(out, it.sort);
    out.push(it.tag);
    emit_index(out, it.index);
    if it.tag == 2 { emit_index(out, it.aux); }
    else { emit_name(c, out, it.name); }
}

fn emit_desc(out: u8[>..]&, d: CompDescriptor) {
    emit_sort(out, d.sort);
    if d.sort == 2 {
        out.push(1);
        emit_value(out, d.index);
    } else if d.sort == 3 {
        out.push(d.flags);
        if d.flags == 0 { emit_index(out, d.index); }
    } else { emit_index(out, d.index); }
}

fn emit_core_desc(out: u8[>..]&, d: CompDescriptor) {
    out.push(d.sort & 127);
    if d.sort == CORE_TABLE || d.sort == CORE_MEMORY {
        if d.sort == CORE_TABLE { out.push(d.element); out.push(d.flags & 5); }
        else { out.push(d.flags); }
        emit_unsigned(out, d.minimum);
        if (d.flags & 1) != 0 { emit_unsigned(out, d.maximum); }
    } else if d.sort == CORE_GLOBAL { out.push(d.element); out.push(d.flags); }
    else {
        if d.sort == 0x84 { out.push(0); }
        emit_index(out, d.index);
    }
}

fn emit_results(c: const Component&, out: u8[>..]&, it: CompItem, end: i64) {
    if !it.named_results {
        out.push(0);
        emit_value(out, c.fields[it.results].value);
        return;
    }
    out.push(1);
    emit_index(out, end-it.results);
    for i in it.results..end {
        emit_name(c, out, c.fields[i].name);
        emit_value(out, c.fields[i].value);
    }
}

fn item_count(c: const Component&, start: i64, end: i64) -> i64 {
    var i = start;
    var n: i64 = 0;
    while i < end { n += 1; i = c.items[i].next; }
    return n;
}

recursive fn emit_type(c: const Component&, out: u8[>..]&, id: i64) {
    let it = c.items[id];
    let tag = it.tag;
    out.push(tag);
    if tag == 0x50 || tag == 0x41 || tag == 0x42 {
        emit_index(out, item_count(c, id+1, it.next));
        var i = id+1;
        while i < it.next {
            let d = c.items[i];
            out.push(d.decl);
            if d.decl == 1 || (tag != 0x50 && d.decl == 0) { emit_type(c, out, i); }
            else if tag == 0x50 {
                if d.decl == 2 {
                    out.push(d.sort & 127);
                    out.push(1);
                    emit_index(out, d.index);
                    emit_index(out, d.aux);
                } else {
                    if d.decl == 0 { emit_name(c, out, d.module_name); }
                    emit_name(c, out, d.name);
                    emit_core_desc(out, d.desc);
                }
            } else if d.decl == 2 { emit_alias(c, out, d); }
            else {
                emit_name(c, out, d.name, true);
                emit_desc(out, d.desc);
            }
            i = d.next;
        }
    } else if tag == 0x60 {
        emit_index(out, it.results-it.first);
        for i in it.first..it.results { out.push(c.fields[i].value as u8); }
        emit_index(out, it.end-it.results);
        for i in it.results..it.end { out.push(c.fields[i].value as u8); }
    } else if tag == 0x3f {
        out.push(it.sort);
        emit_opt_index(out, it.index);
    } else if tag == 0x68 || tag == 0x69 { emit_index(out, it.index); }
    else if !primitive_opcode(tag) {
        let function = tag == 0x40 || tag == 0x43;
        let end = if function { it.results } else { it.end };
        if function || tag == 0x72 || tag == 0x71 || (tag >= 0x6d && tag <= 0x6f) { emit_index(out, end-it.first); }
        for i in it.first..end {
            let f = c.fields[i];
            if function || tag == 0x72 || tag == 0x71 || tag == 0x6e || tag == 0x6d { emit_name(c, out, f.name); }
            if tag == 0x65 || tag == 0x66 || tag == 0x6a || tag == 0x71 {
                out.push(if f.value == NO_VALUE { 0 } else { 1 });
            }
            if f.value != NO_VALUE { emit_value(out, f.value); }
            if tag == 0x71 { emit_opt_index(out, f.refines); }
        }
        if function { emit_results(c, out, it, it.end); }
    }
}

fn emit_canon(c: const Component&, out: u8[>..]&, it: CompItem) {
    let tag = it.tag;
    out.push(tag);
    if tag < 2 || tag == 12 || tag == 32 || tag == 33 { out.push(0); }
    if tag == 10 || tag == 11 { out.push(it.sort); }
    if it.index >= 0 { emit_index(out, it.index); }
    if it.aux >= 0 && tag != 0 { out.push(it.aux as u8); }
    if tag == 9 { emit_results(c, out, it, it.options); }
    if tag < 2 || tag == 9 || tag == 15 || tag == 16 || tag == 22 || tag == 23 || tag == 28 || tag == 29 {
        emit_index(out, it.end-it.options);
        for i in it.options..it.end {
            let f = c.fields[i];
            out.push(f.sort);
            if f.value >= 0 { emit_index(out, f.value); }
        }
        if tag == 0 { emit_index(out, it.aux); }
    }
}

fn emit_item(c: const Component&, out: u8[>..]&, section: u8, id: i64) {
    let it = c.items[id];
    if section == 2 || section == 5 {
        out.push(it.tag);
        if it.tag == 0 { emit_index(out, it.index); }
        emit_index(out, it.end-it.first);
        for i in it.first..it.end {
            let f = c.fields[i];
            emit_name(c, out, f.name, section == 5 && it.tag == 1);
            if section == 2 { out.push(f.sort & 127); }
            else { emit_sort(out, f.sort); }
            emit_index(out, f.value);
        }
    } else if section == 3 || section == 7 { emit_type(c, out, id); }
    else if section == 6 { emit_alias(c, out, it); }
    else if section == 8 { emit_canon(c, out, it); }
    else if section == 9 {
        emit_index(out, it.index);
        emit_index(out, it.end-it.first);
        for i in it.first..it.end { emit_index(out, c.fields[i].value); }
        emit_index(out, it.aux);
    } else if section == 10 {
        emit_name(c, out, it.name, true);
        emit_desc(out, it.desc);
    } else if section == 11 {
        emit_name(c, out, it.name, true);
        emit_sort(out, it.sort);
        emit_index(out, it.index);
        if it.desc.sort == 0 { out.push(0); }
        else { out.push(1); emit_desc(out, it.desc); }
    }
}

// Reserve space for a section length and compact its prefix once the
// recursively encoded payload size is known.
fn finish_section(out: u8[>..]&, start: i64) {
    var size = out.len-start-5;
    var i = start;
    while size >= 128 {
        out[i] = ((size & 127) as u8) | 128;
        size >>= 7;
        i += 1;
    }
    out[i] = size as u8;
    let gap = start+4-i;
    if gap > 0 {
        for j in start+5..out.len { out[j-gap] = out[j]; }
        out.resize(out.len-gap);
    }
}

recursive fn emit_sections(c: const Component&, out: u8[>..]&, first: i64, end: i64) {
    let header: u8[8] = [0,97,115,109,13,0,1,0];
    out.append(header);
    var i = first;
    while i < end {
        let sec = c.sections[i];
        out.push(sec.id);
        if sec.id == 1 {
            emit_index(out, sec.span.end-sec.span.start);
            out.append(c.bytes[sec.span.start..sec.span.end]);
        } else {
            let start = out.len;
            out.resize(start+5, 0);
            if sec.id == 0 {
                emit_name(c, out, sec.name);
                out.append(c.bytes[sec.name.span.end..sec.span.end]);
            } else if sec.id == 4 { emit_sections(c, out, i+1, sec.next); }
            else {
                if sec.id != 9 { emit_index(out, item_count(c, sec.first, sec.end)); }
                var j = sec.first;
                while j < sec.end {
                    emit_item(c, out, sec.id, j);
                    j = c.items[j].next;
                }
            }
            finish_section(out, start);
        }
        i = sec.next;
    }
}

fn encode_component(c: const Component&, out: u8[>..]&) {
    out.clear();
    emit_sections(c, out, 0, c.sections.len);
}
