namespace wcomp;

import std;
import types.error;
import types.types;
import component.reader;
import component.sections;
import component.scope;

fn core_signature(c: const Component&, it: CompItem) -> StaticInfo {
    var callback = it.results-it.first == 3 && it.end-it.results == 1;
    for i in it.first..it.end {
        if c.fields[i].value != 0x7f { callback = false; }
    }
    return StaticInfo { tag: 0x60, callback: callback, .. };
}

recursive fn check_core_type(c: const Component&, v: CompState&, id: i64) {
    let it = c.items[id];
    if it.tag == 0x60 {
        let info = save_info(v, core_signature(c, it));
        push_index(v, CORE_TYPE, info);
        return;
    }
    let group = new_group(v);
    begin_scope(v);
    var i = id+1;
    while i < it.next && !rejected(v) {
        let d = c.items[i];
        if d.decl == 1 { check_core_type(c, v, i); }
        else if d.decl == 2 {
            if d.sort == CORE_TYPE { push_index(v, CORE_TYPE); }
        } else if d.desc.sort == CORE_FUNC {
            let info = checked_index(v, CORE_TYPE, d.desc.index, 0, "core module type func");
            if d.decl == 3 && v.infos[info].tag == 0x60 { add_name(c, v, group, d.name, CORE_FUNC, info); }
        } else if d.decl == 3 && d.desc.sort == CORE_MEMORY {
            let info = save_info(v, StaticInfo { memory64: (d.desc.flags & 4) != 0, .. });
            add_name(c, v, group, d.name, CORE_MEMORY, info);
        }
        i = d.next;
    }
    end_scope(v);
    let info = save_info(v, StaticInfo { tag: 0x50, shape: group, .. });
    push_index(v, CORE_TYPE, info);
}

fn check_values(c: const Component&, v: CompState&, first: i64, end: i64, label: const u8[:], task: bool = false) -> ValueInfo {
    let group = new_group(v);
    var result = ValueInfo {};
    for i in first..end {
        let f = c.fields[i];
        if !unique_name(c, v, group, f.name, label) { break; }
        add_name(c, v, group, f.name);
        let info = value_info(v, f.value);
        if rejected(v) { break; }
        if task && info.borrowed { invalid(v, "canon task.return result cannot contain a borrow handle"); break; }
        combine_info(result, info);
    }
    return result;
}

fn check_aggregate(c: const Component&, v: CompState&, it: CompItem) -> ValueInfo {
    let tag = it.tag;
    let count = it.end-it.first;
    var info = ValueInfo {};
    if count == 0 {
        if tag == 0x72 { invalid(v, "record type must have at least one field"); }
        if tag == 0x71 { invalid(v, "variant type must have at least one case"); }
        if tag == 0x6f { invalid(v, "tuple type must have at least one element"); }
        if tag == 0x6e { invalid(v, "flags type must have at least one flag"); }
        if tag == 0x6d { invalid(v, "enum type must have at least one case"); }
        return info;
    }
    let group = new_group(v);
    let variant = tag == 0x71 || tag == 0x6a || tag == 0x6b;
    for i in it.first..it.end {
        let f = c.fields[i];
        if tag == 0x72 || tag == 0x71 || tag == 0x6e || tag == 0x6d {
            let label = if tag == 0x72 { "record field" } else if tag == 0x71 { "variant case" } else if tag == 0x6e { "flag label" } else { "enum case" };
            if !unique_name(c, v, group, f.name, label) { return info; }
            add_name(c, v, group, f.name);
        }
        let child = value_info(v, f.value);
        if rejected(v) { return info; }
        combine_info(info, child, variant);
        if f.refines >= i-it.first {
            var msg: u8[>..] = [];
            format(msg, "variant refines index ", f.refines, " out of bounds for case ", i-it.first);
            invalid(v, msg);
            return info;
        }
    }
    if variant { info.flat += 1; }
    if tag == 0x70 { info.pointer = true; info.flat = 2; }
    if tag == 0x6e { info.flat = (count+31)/32; }
    if tag == 0x6d { info.flat = 1; }
    return info;
}

fn check_simple_type(c: const Component&, v: CompState&, it: CompItem) -> StaticInfo {
    let tag = it.tag;
    var info = StaticInfo { tag: tag, .. };
    if tag == 0x40 || tag == 0x43 {
        info.value = check_values(c, v, it.first, it.results, "function parameter");
        info.result = check_values(c, v, it.results, it.end, "function named result");
    } else if tag == 0x3f {
        if it.sort != 0x7f { invalid(v, "resource representation type must be core i32"); }
        if it.index >= 0 { let _ = checked_index(v, CORE_FUNC, it.index); }
        info.local_resource = true;
    } else if primitive_opcode(tag) {
        info.value = value_info(v, (tag as i64)-128);
    } else if tag == 0x69 || tag == 0x68 {
        let resource = lookup(v, 3, it.index);
        if resource < 0 || v.infos[resource].tag != 0x3f {
            var msg: u8[>..] = [];
            format(msg, "own/borrow type index ", it.index, " does not refer to a resource type");
            invalid(v, msg);
        }
        info.value = ValueInfo { flat: 1, borrowed: tag == 0x68, .. };
    } else if tag == 0x65 || tag == 0x66 {
        info.value.flat = 1;
        info.result = value_info(v, c.fields[it.first].value);
        if info.result.borrowed {
            if tag == 0x65 { invalid(v, "future payload type cannot transitively contain a borrow handle"); }
            else { invalid(v, "stream payload type cannot transitively contain a borrow handle"); }
        }
    } else { info.value = check_aggregate(c, v, it); }
    return info;
}

recursive fn check_component_type(c: const Component&, v: CompState&, id: i64, max_depth: i64) {
    let it = c.items[id];
    if max_depth < 0 {
        v.err = wtype::err_new(wtype::ErrorKind.ResourceLimit, "component type nesting depth exceeded");
        return;
    }
    if it.tag != 0x41 && it.tag != 0x42 {
        let info = check_simple_type(c, v, it);
        let index = save_info(v, info);
        push_index(v, 3, index);
        return;
    }
    let exports = new_group(v);
    let imports = new_group(v);
    begin_scope(v);
    var i = id+1;
    while i < it.next && !rejected(v) {
        let d = c.items[i];
        if d.decl == 0 { check_core_type(c, v, i); }
        else if d.decl == 1 { check_component_type(c, v, i, max_depth-1); }
        else if d.decl == 2 { check_alias(c, v, d); }
        else {
            let group = if d.decl == 3 { imports } else { exports };
            let kind = if d.decl == 3 { "import" } else { "export" };
            let suffix = if it.tag == 0x42 { " in instance type" } else { " in component type" };
            if !unique_name(c, v, group, d.name, kind, suffix) { break; }
            let info = check_desc(v, d.desc);
            add_name(c, v, group, d.name, d.desc.sort, info);
            push_index(v, d.desc.sort, info);
        }
        i = d.next;
    }
    end_scope(v);
    let index = save_info(v, StaticInfo { tag: it.tag, shape: exports, .. });
    push_index(v, 3, index);
}
