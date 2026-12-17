namespace wcomp;

import component.reader;
import component.sections;
import component.encode;

// Index the source component's type space, including exported and aliased
// types. A negative item denotes an entry that cannot leave its scope.
struct SourceType {
    section: u8 = 0,
    item: i64 = -1,
    external: i64 = -1,
    mapped: i64 = -1,
}

fn index_types(c: const Component&, first: i64, external: const i64[:], types: SourceType[>..]&) {
    types.clear();
    var instances: i64[>..] = [];
    var input = first;
    var i: i64 = 0;
    while i < c.sections.len {
        let sec = c.sections[i];
        i = sec.next;
        if sec.id != 5 && sec.id != 6 && sec.id != 7 && sec.id != 10 && sec.id != 11 { continue; }
        var j = sec.first;
        while j < sec.end {
            let at = j;
            let it = c.items[j];
            j = it.next;
            if sec.id == 7 {
                types.push(SourceType { section: 7,item: at, .. });
            } else if sec.id == 10 {
                if it.desc.sort == 5 { instances.push(external[input]); }
                if it.desc.sort == 3 { types.push(SourceType { section: 10,item: at,external: external[input], .. }); }
                input += 1;
            } else if sec.id == 5 || it.sort == 5 { instances.push(-1); }
            else if it.sort == 3 {
                var t = SourceType {};
                if sec.id == 11 && it.index >= 0 && it.index < types.len { t = types[it.index]; }
                else if sec.id == 6 && it.tag == 2 && it.index == 0 && it.aux >= 0 && it.aux < types.len { t = types[it.aux]; }
                else if sec.id == 6 && it.tag == 0 && it.index >= 0 && it.index < instances.len {
                    t = SourceType { section: 6,item: at,external: instances[it.index], .. };
                }
                types.push(t);
            }
        }
    }
}

fn wrapper_section(out: u8[>..]&, id: u8, count: i64, data: const u8[:]) {
    if count == 0 { return; }
    out.push(id);
    let at = out.len;
    out.resize(at+5,0);
    emit_index(out,count);
    out.append(data);
    finish_section(out,at);
}

// Lift only dependencies of a public import, in declaration traversal order.
// Reuse the encoder with temporary field indices, leaving the source intact.
recursive fn lift_import_type(c: Component&, types: SourceType[:], idx: i64, next: i64&, out: u8[>..]&, data: u8[>..]&, depth: i64) -> i64 {
    let limits = ComponentLimits {};
    if idx < 0 || idx >= types.len || depth > limits.max_type_depth || out.len > limits.max_component_bytes { return -1; }
    let t = types[idx];
    if t.item < 0 { return -1; }
    if t.mapped >= 0 { return t.mapped; }
    var it = c.items[t.item];
    if t.section == 10 {
        if it.desc.flags == 1 { return t.external; }
        return lift_import_type(c,types,it.desc.index,next,out,data,depth+1);
    }
    data.clear();
    if t.section == 6 {
        if t.external < 0 { return -1; }
        it.index = t.external;
        emit_alias(c,data,it);
    } else if it.tag == 0x41 || it.tag == 0x42 {
        data.push(it.tag);
        data.push(0);
    } else {
        if it.tag == 0x3f { return -2; }
        let original = it;
        if it.tag == 0x69 || it.tag == 0x68 {
            it.index = lift_import_type(c,types,it.index,next,out,data,depth+1);
            if it.index < 0 { return it.index; }
        }
        let base = c.fields.len;
        for i in it.first..it.end {
            var f = c.fields[i];
            if f.value >= 0 {
                f.value = lift_import_type(c,types,f.value,next,out,data,depth+1);
                if f.value < 0 { return f.value; }
            }
            c.fields.push(f);
        }
        it.results += base-it.first;
        it.first = base;
        it.end = c.fields.len;
        c.items[t.item] = it;
        emit_type(c,data,t.item);
        c.items[t.item] = original;
        c.fields.resize(base,CompField {});
    }
    wrapper_section(out,t.section,1,data);
    data.clear();
    types[idx].mapped = next;
    next += 1;
    return next-1;
}
