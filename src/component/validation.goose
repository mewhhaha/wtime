namespace wcomp;

import std;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import component.reader;
import component.sections;
import component.scope;
import component.validation_types;
import component.validation_canon;

fn check_core_module(c: const Component&, v: CompState&, span: wtype::Span) {
    var m = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    let decoded = wdec::decode_module(c.bytes[span.start..span.end], features, limits, m);
    if !wtype::err_is_ok(decoded) { v.err = decoded; return; }
    let valid = wval::validate_module(m, features, limits);
    if !wtype::err_is_ok(valid) { v.err = valid; return; }
    v.module_resources.push(ModuleResources { m.memories.len,m.tables.len,
        wdec::mod_total_memories(m),wdec::mod_total_tables(m) });
    let group = new_group(v);
    for exp in m.exports {
        let name = CompName { span: wtype::Span { start: span.start+exp.name.start, end: span.start+exp.name.end }, .. };
        if exp.kind == wtype::ExternalKind.Memory {
            let mem, found = wdec::mod_memory_type(m, exp.index);
            if found {
                let info = save_info(v, StaticInfo { memory64: mem.index_type == wtype::IndexType.I64, .. });
                add_name(c, v, group, name, CORE_MEMORY, info);
            }
        } else if exp.kind == wtype::ExternalKind.Func {
            let idx, found = wdec::mod_func_type_idx(m, exp.index);
            if found {
                let ty = m.subtypes[idx];
                var callback = ty.len1 == 3 && ty.len2 == 1;
                if callback {
                    for i in 3 {
                        if m.val_types[ty.start1+i].kind != wtype::ValKind.I32 { callback = false; }
                    }
                    if m.val_types[ty.start2].kind != wtype::ValKind.I32 { callback = false; }
                }
                let info = save_info(v, StaticInfo { tag: 0x60, callback: callback, .. });
                add_name(c, v, group, name, CORE_FUNC, info);
            }
        }
    }
    let id = save_info(v, StaticInfo { shape: group, .. });
    push_index(v, CORE_MODULE, id);
}

fn check_item(c: const Component&, v: CompState&, tag: u8, id: i64, imports: i64, exports: i64, type_depth: i64) {
    let it = c.items[id];
    if tag == 2 || tag == 5 { check_instance(c, v, it, tag == 2); }
    else if tag == 3 { check_core_type(c, v, id); }
    else if tag == 6 { check_alias(c, v, it); }
    else if tag == 7 { check_component_type(c, v, id, type_depth); }
    else if tag == 8 { check_canon(c, v, it); }
    else if tag == 9 {
        let _ = checked_index(v, 1, it.index);
        for i in it.first..it.end {
            let _ = checked_index(v, 2, c.fields[i].value);
            if rejected(v) { return; }
        }
        push_index(v, 2, 0, it.aux);
    } else if tag == 10 {
        if !unique_name(c, v, imports, it.name, "component import") { return; }
        let info = check_desc(v, it.desc);
        add_name(c, v, imports, it.name, it.desc.sort, info);
        push_index(v, it.desc.sort, info);
    } else if tag == 11 {
        if !unique_name(c, v, exports, it.name, "component export") { return; }
        let info = checked_index(v, it.sort, it.index);
        if it.desc.sort != 0 { let _ = check_desc(v, it.desc); }
        add_name(c, v, exports, it.name, it.sort, info);
        // An export is also a new entry in its original index space.
        push_index(v, it.sort, info);
    }
}

recursive fn check_sections(c: const Component&, v: CompState&, first: i64, end: i64, limits: const ComponentLimits&) {
    if v.spaces.len/SPACE_COUNT > limits.max_nesting_depth {
        v.err = wtype::err_new(wtype::ErrorKind.ResourceLimit, "component nesting depth exceeded");
        return;
    }
    begin_scope(v);
    let imports = new_group(v);
    let exports = new_group(v);
    var i = first;
    while i < end && !rejected(v) {
        let sec = c.sections[i];
        if sec.id == 1 { check_core_module(c, v, sec.span); }
        else if sec.id == 4 {
            check_sections(c, v, i+1, sec.next, limits);
            push_index(v, 4);
        } else {
            var j = sec.first;
            while j < sec.end && !rejected(v) {
                check_item(c, v, sec.id, j, imports, exports, limits.max_type_depth);
                j = c.items[j].next;
            }
        }
        i = sec.next;
    }
    end_scope(v);
}

fn validate_component(c: const Component&, limits: ComponentLimits = ComponentLimits {}) -> wtype::Error {
    var v = CompState {};
    return validate_with_state(c,limits,v);
}

fn validate_with_state(c: const Component&, limits: ComponentLimits, v: CompState&) -> wtype::Error {
    v.infos.push(StaticInfo {});
    check_sections(c, v, 0, c.sections.len, limits);
    return v.err;
}
