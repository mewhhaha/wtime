namespace wcomp;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;
import component.binary;
import component.error;
import component.linker;
import component.native;
import component.precompiled;
import aot.serialized;
import component.reader;
import component.sections;
import component.scope;
import component.resource;
import component.canonical;

fn runtime_type(inst: ComponentInstance&, v: const CompState&, c: const Component&, id: i64) -> i64 {
    let it = c.items[id];
    let l = &inst.bindings;
    if primitive_opcode(it.tag) { return it.tag as i64; }
    if it.tag == 0x40 || it.tag == 0x43 {
        var result: i64 = 0;
        if it.end-it.results == 1 { result = runtime_valtype(v, c.fields[it.results].value); }
        else if it.end > it.results { result = runtime_fields(l, v, c, it.results, it.end, 0x72); }
        return runtime_fields(l, v, c, it.first, it.results, it.tag, result);
    }
    if it.tag == 0x41 || it.tag == 0x42 {
        return intern_type(l, RuntimeType { tag: it.tag, declaration: id, .. });
    }
    if it.tag == 0x3f {
        let ty = fresh_resource_type_id();
        var dtor = ResourceDestructor {};
        if it.index >= 0 {
            dtor = ResourceDestructor { store_id: inst.store_id, kind: DestructorKind.Guest, id: lookup(v, CORE_FUNC, it.index) as u32 };
        }
        register_type(inst.resources, ty, "", true, dtor);
        return intern_type(l, RuntimeType { tag: it.tag, resource: ty, .. });
    }
    if it.tag == 0x68 || it.tag == 0x69 {
        let resource = lookup(v, 3, it.index);
        if resource < 128 || l.types[resource-128].tag != 0x3f { return -1; }
        return intern_type(l, RuntimeType { tag: it.tag, resource: l.types[resource-128].resource, .. });
    }
    return runtime_fields(l, v, c, it.first, it.end, it.tag);
}

fn runtime_alias(l: const ComponentLinker&, v: CompState&, c: const Component&, it: CompItem) -> ComponentError {
    if it.tag == 2 {
        if it.index >= v.spaces.len/SPACE_COUNT { return link_error("outer alias exceeds scope depth"); }
        let index = lookup(v, it.sort, it.aux, it.index);
        if index < 0 { return link_error("outer alias index out of bounds"); }
        push_index(v, it.sort, index);
        return ComponentError {};
    }
    let group = lookup(v, if it.tag == 1 { CORE_INSTANCE } else { 5 }, it.index);
    let name = comp_name(c, it.name);
    let member = binding_index(l, group, name, it.sort, it.tag == 0);
    if member < 0 {
        var msg: u8[>..] = [];
        format(msg, if it.tag == 1 { "core" } else { "component" }, " instance ", it.index, " has no export '", name, "'");
        return link_error(msg);
    }
    push_index(v, it.sort, l.members[member].index);
    return ComponentError {};
}

// The linker's field types are interned, including record labels. Only
// function parameter labels can differ between compatible signatures.
fn compatible_signature(l: const ComponentLinker&, actual: i64, expected: i64) -> bool {
    if actual == expected { return true; }
    if actual < 128 || expected < 128 { return false; }
    let a = l.types[actual-128];
    let b = l.types[expected-128];
    if a.tag != b.tag || (a.tag != 0x40 && a.tag != 0x43) || a.result != b.result ||
        a.end-a.first != b.end-b.first { return false; }
    for i in a.end-a.first {
        if l.fields[a.first+i].ty != l.fields[b.first+i].ty { return false; }
    }
    return true;
}

fn debug_label(l: const ComponentLinker&, field: TypeField, out: u8[>..]&) {
    out.push(34);
    for b in l.names[field.name.start..field.name.end] {
        if out.len >= 256 { break; }
        if b == 34 || b == 92 { out.push(92); }
        out.push(b);
    }
    out.push(34);
}

// Render Rust's ComponentFuncType debug syntax. Bound expansion by the
// ComponentError message size even when a nested type is reused many times.
recursive fn debug_component_type(l: const ComponentLinker&, id: i64, optional: bool, out: u8[>..]&) {
    if out.len >= 256 { return; }
    if id == 0 { out.append("None"); return; }
    if optional { out.append("Some("); }
    if id < 128 {
        let primitives: const u8[:][13] = ["Bool","S8","U8","S16","U16","S32","U32","S64","U64","F32","F64","Char","String"];
        if id >= STRING { out.append(primitives[BOOL-id]); }
        else { out.append("ErrorContext"); }
    } else {
        let t = l.types[id-128];
        let k = t.tag;
        let func = k == 0x40 || k == 0x43;
        if func { out.append("ComponentFuncType { params: ["); }
        else if k == 0x72 { out.append("Record(["); }
        else if k == 0x71 { out.append("Variant(["); }
        else if k == 0x70 { out.append("List("); }
        else if k == 0x6f { out.append("Tuple(["); }
        else if k == 0x6e { out.append("Flags(["); }
        else if k == 0x6d { out.append("Enum(["); }
        else if k == 0x6b { out.append("Option("); }
        else if k == 0x6a { out.append("Result { "); }
        else if k == 0x68 || k == 0x69 { format(out, if k == 0x69 { "Own(" } else { "Borrow(" }, "ResourceTypeId(", t.resource, ")"); }
        else if k == 0x65 { out.append("Future("); }
        else if k == 0x66 { out.append("Stream("); }
        if (k == 0x65 || k == 0x66) && t.first == t.end { out.append("None"); }
        for i in t.first..t.end {
            if out.len >= 256 { return; }
            let field = l.fields[i];
            if i != t.first { out.append(", "); }
            if k == 0x6e || k == 0x6d { debug_label(l,field,out); continue; }
            if func || k == 0x72 {
                out.push(40);
                debug_label(l,field,out);
                out.append(", ");
            } else if k == 0x71 {
                out.append("VariantCase { name: ");
                debug_label(l,field,out);
                out.append(", ty: ");
            } else if k == 0x6a { out.append(if i == t.first { "ok: " } else { "err: " }); }
            debug_component_type(l,field.ty,k == 0x71 || k == 0x6a || k == 0x65 || k == 0x66,out);
            if func || k == 0x72 { out.push(41); }
            else if k == 0x71 { out.append(" }"); }
        }
        if func {
            out.append("], result: ");
            debug_component_type(l,t.result,true,out);
            out.append(if k == 0x43 { ", is_async: true }" } else { ", is_async: false }" });
        } else if k == 0x6a { out.append(" }"); }
        else {
            if k == 0x72 || k == 0x71 || k == 0x6f || k == 0x6e || k == 0x6d { out.push(93); }
            out.push(41);
        }
    }
    if optional { out.push(41); }
}

// Resolve a required interface in its own local index spaces, using the
// actual exported resource IDs before resolving subsequent function types.
recursive fn apply_import(inst: ComponentInstance&, v: CompState&, c: const Component&, it: CompItem,
    group: i64, versions: bool, depth: i64) -> ComponentError {
    let name = comp_name(c, it.name);
    let d = it.desc;
    let l = &inst.bindings;
    let member = binding_index(l, group, name, d.sort, versions);
    if member < 0 {
        var msg: u8[..256] = "";
        format(msg, "missing component import '", name[..if name.len > 200 { 200 } else { name.len }], "'");
        return link_error(msg);
    }
    let actual = l.members[member].index;
    if d.sort == 1 {
        let expected = lookup(v, 3, d.index);
        let signature = l.funcs[actual].signature;
        if !compatible_signature(l, signature, expected) {
            var msg: u8[>..] = [];
            format(msg, "function import '", name[..if name.len > 256 { 256 } else { name.len }], "' type mismatch: host provides ");
            debug_component_type(l,signature,false,msg);
            msg.append(", component expects ");
            debug_component_type(l,expected,false,msg);
            return link_error(msg);
        }
    } else if d.sort == 5 {
        let expected = lookup(v, 3, d.index);
        if expected < 128 || l.types[expected-128].tag != 0x42 { return link_error("expected an instance type"); }
        let decl = l.types[expected-128].declaration;
        if depth <= 0 { return link_error("instance type nesting depth exceeded"); }
        begin_scope(v);
        var i = decl+1;
        while i < c.items[decl].next {
            let item = c.items[i];
            var err = ComponentError {};
            if item.decl == 0 { push_index(v, CORE_TYPE, i); }
            else if item.decl == 1 {
                let ty = runtime_type(inst, v, c, i);
                if ty < 0 { return link_error("expected a resource type"); }
                push_index(v, 3, ty);
            } else if item.decl == 2 { err = runtime_alias(l, v, c, item); }
            else { err = apply_import(inst, v, c, item, actual, true, depth-1); }
            if err.kind != ComponentErrorKind.None { return err; }
            i = item.next;
        }
        end_scope(v);
    } else if d.sort == 3 {
        if d.flags == 1 {
            if actual < 128 || l.types[actual-128].tag != 0x3f { return link_error("expected a resource type"); }
        } else if lookup(v, 3, d.index) != actual { return link_error("type import mismatch"); }
    }
    push_index(v, d.sort, actual);
    return ComponentError {};
}

fn core_sort(kind: wtype::ExternalKind) -> u8 {
    if kind == wtype::ExternalKind.Table { return CORE_TABLE; }
    if kind == wtype::ExternalKind.Memory { return CORE_MEMORY; }
    if kind == wtype::ExternalKind.Global { return CORE_GLOBAL; }
    if kind == wtype::ExternalKind.Tag { return 0x84; }
    return CORE_FUNC;
}

fn instantiate_core<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, v: CompState&, c: const Component&, it: CompItem) -> ComponentError {
    let l = &inst.bindings;
    let previous = s.scope;
    let entries = s.links.len;
    let bytes = s.link_bytes.len;
    // Component arguments are the only visible namespaces. Isolate other
    // Store users even if they registered the same module and field names.
    s.scope = -1;
    for entry in s.links { if entry.scope <= s.scope { s.scope = entry.scope-1; } }
    for i in it.first..it.end {
        let field = c.fields[i];
        let group = lookup(v, CORE_INSTANCE, field.value);
        for j in l.members.len {
            let b = l.members[j];
            if b.group == group { wrt::store_define_link(s, comp_name(c, field.name), member_name(l, j), core_external(b)); }
        }
    }
    let module_id = lookup(v, CORE_MODULE, it.index);
    if inst.native_modules.len > 0 {
        let group = new_bag(l);
        let e = bind_native(eng,s,inst,module_id,group) { kind,addr =>
            dispatch_component(eng,s,inst,kind,addr,H)
        };
        s.scope = previous;
        s.links.resize(entries,wrt::LinkEntry {});
        s.link_bytes.resize(bytes,0);
        if e.kind == ComponentErrorKind.None { push_index(v,CORE_INSTANCE,group); }
        return e;
    }
    let id, err = wrt::instantiate_module_with_host(eng, s, module_id, true) { kind, addr =>
        dispatch_component(eng, s, inst, kind, addr, H)
    };
    s.scope = previous;
    s.links.resize(entries, wrt::LinkEntry {});
    s.link_bytes.resize(bytes, 0);
    if !wtype::err_is_ok(err) {
        if inst.error.kind != ComponentErrorKind.None { return inst.error; }
        return runtime_error(err);
    }
    let group = new_bag(l);
    let module_instance = s.instances[id];
    for j in module_instance.exports_start..module_instance.exports_start+module_instance.exports_len {
        let exp = s.inst_exports[j];
        bind_member(l, group, s.name_bytes[exp.name_start..exp.name_start+exp.name_len], core_sort(exp.val.kind), exp.val.addr as i64);
    }
    push_index(v, CORE_INSTANCE, group);
    return ComponentError {};
}

fn inline_bag(l: ComponentLinker&, v: const CompState&, c: const Component&, it: CompItem) -> i64 {
    let group = new_bag(l);
    for j in it.first..it.end {
        let field = c.fields[j];
        bind_member(l, group, comp_name(c, field.name), field.sort, lookup(v, field.sort, field.value));
    }
    return group;
}

fn start_component<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, v: CompState&, c: const Component&, it: CompItem) -> ComponentError {
    var args: ComponentVal[>..] = [];
    for j in it.first..it.end {
        let idx = lookup(v, 2, c.fields[j].value);
        if idx < 0 { return link_error("start arg value out of bounds"); }
        args.push(inst.bindings.values[idx]);
    }
    var result = ComponentVal {};
    let e = invoke_component(eng, s, inst, lookup(v, 1, it.index), args, result, H);
    if e.kind != ComponentErrorKind.None { return e; }
    if it.aux > 0 {
        if result.ty == 0 { return link_error("start function expected result value but got none"); }
        if it.aux != 1 { return link_error("start result count mismatch"); }
        push_index(v, 2, inst.bindings.values.len);
        inst.bindings.values.push(result);
    }
    return ComponentError {};
}

// During preparation, resolve host bindings and component types without
// touching a Store. Core addresses are opaque to the component type system.
// Actual memory, function and adapter checks still run at instantiation.
fn plan_item(kind: u8, inst: ComponentInstance&, v: CompState&, it: CompItem) -> ComponentError {
    if kind == 2 { push_index(v, CORE_INSTANCE); }
    else if kind == 6 { push_index(v, it.sort); }
    else if kind == 9 {
        if it.aux > 1 { return link_error("start result count mismatch"); }
        if it.aux == 1 { push_index(v, 2); }
    } else if it.tag == 0 {
        let l = &inst.bindings;
        push_index(v, 1, l.funcs.len);
        l.funcs.push(ComponentFunc { signature: lookup(v, 3, it.aux), host: false, address: 0, .. });
    } else { push_index(v, CORE_FUNC); }
    return ComponentError {};
}

fn execute_item<H>(eng: wrt::Engine&, s: wrt::Store&, c: const Component&, kind: u8,
    inst: ComponentInstance&, v: CompState&, it: CompItem) -> ComponentError {
    if kind == 2 { return instantiate_core(eng, s, inst, v, c, it, H); }
    if kind == 6 { return runtime_alias(inst.bindings, v, c, it); }
    if kind == 8 { return canonical_decl(eng, s, inst, v, c, it); }
    return start_component(eng, s, inst, v, c, it, H);
}

recursive fn eval_sections<H>(eng: wrt::Engine&, inst: ComponentInstance&, v: CompState&,
    c: const Component&, first: i64, end: i64, imports: i64, exports: i64, modules: const i64[:]) -> ComponentError {
    let limits = inst.limits;
    if v.spaces.len/SPACE_COUNT > limits.max_nesting_depth { return link_error("component nesting depth exceeded"); }
    begin_scope(v);
    let l = &inst.bindings;
    var i = first;
    while i < end {
        let sec = c.sections[i];
        if sec.id == 1 && modules.len > 0 { push_index(v, CORE_MODULE, modules[i]); }
        else if sec.id == 1 {
            let module_id, e = wrt::engine_compile_index(eng, c.bytes[sec.span.start..sec.span.end]);
            if !wtype::err_is_ok(e) { return runtime_error(e); }
            push_index(v, CORE_MODULE, module_id);
        } else if sec.id == 4 { push_index(v, 4, i); }
        else {
            var j = sec.first;
            while j < sec.end {
                let it = c.items[j];
                var err = ComponentError {};
                if (sec.id == 2 && it.tag == 0) || (sec.id == 6 && it.tag == 1) || sec.id == 8 || sec.id == 9 {
                    inst.declaring_scope = if imports == 0 { 0 } else { exports };
                    err = H(sec.id, inst, v, it);
                } else if sec.id == 2 || sec.id == 5 {
                    var group = inline_bag(l, v, c, it);
                    if it.tag == 0 {
                        let child = lookup(v, 4, it.index);
                        let args = group;
                        group = new_bag(l);
                        err = eval_sections(eng, inst, v, c, child+1, c.sections[child].next, args, group, modules, H);
                    }
                    push_index(v, if sec.id == 2 { CORE_INSTANCE } else { 5 }, group);
                } else if sec.id == 3 { push_index(v, CORE_TYPE, j); }
                else if sec.id == 6 { err = runtime_alias(l, v, c, it); }
                else if sec.id == 7 {
                    let ty = runtime_type(inst, v, c, j);
                    if ty < 0 { return link_error("expected a resource type"); }
                    push_index(v, 3, ty);
                } else if sec.id == 10 { err = apply_import(inst, v, c, it, imports, imports == 0, limits.max_type_depth); }
                else if sec.id == 11 {
                    let idx = lookup(v, it.sort, it.index);
                    if idx < 0 { return link_error("invalid export index"); }
                    bind_member(l, exports, comp_name(c, it.name), it.sort, idx);
                    push_index(v, it.sort, idx);
                }
                if err.kind != ComponentErrorKind.None { return err; }
                j = it.next;
            }
        }
        i = sec.next;
    }
    end_scope(v);
    return ComponentError {};
}

fn read_component(bytes: const u8[:], c: Component&, limits: ComponentLimits) -> ComponentError {
    let decoded = decode_and_validate(bytes, c, limits);
    if !wtype::err_is_ok(decoded) {
        var e = runtime_error(decoded);
        if decoded.kind == wtype::ErrorKind.Decode { e.kind = ComponentErrorKind.Decode; }
        else if decoded.kind == wtype::ErrorKind.Validation { e.kind = ComponentErrorKind.Validation; }
        else if decoded.kind == wtype::ErrorKind.ResourceLimit { e.kind = ComponentErrorKind.LimitExceeded; }
        return e;
    }
    return ComponentError {};
}

fn link_component<H>(eng: wrt::Engine&, store_id: u64, src: const ComponentLinker&, c: const Component&,
    inst: ComponentInstance&, limits: ComponentLimits, modules: const i64[:]) -> ComponentError {
    inst.store_id = store_id;
    inst.limits = limits;
    inst.resources.max_handles = limits.max_resource_handles;
    copy_linker(src, inst.bindings);
    for r in src.resources {
        register_type(inst.resources, r.id, src.names[r.name.start..r.name.end], false, r.destructor);
    }
    let exports = new_bag(inst.bindings);
    var v = CompState { retain_all: true, .. };
    let err = eval_sections(eng, inst, v, c, 0, c.sections.len, 0, exports, modules, H);
    if err.kind == ComponentErrorKind.None { inst.exports = exports; }
    return err;
}

fn instantiate_component<H>(eng: wrt::Engine&, s: wrt::Store&, src: const ComponentLinker&, bytes: const u8[:],
    inst: ComponentInstance&, limits: ComponentLimits = ComponentLimits {}) -> ComponentError {
    if inst.store_id != 0 || inst.bindings.members.len != 0 { return link_error("component instance already used"); }
    if s.engine_id != eng.engine_id { return link_error("store belongs to another engine"); }
    var c = Component {};
    let e = read_component(bytes, c, limits);
    if e.kind != ComponentErrorKind.None { return e; }
    return instantiate_decoded(eng, s, src, c, inst, limits, H);
}

fn instantiate_decoded<H>(eng: wrt::Engine&, s: wrt::Store&, src: const ComponentLinker&, c: const Component&,
    inst: ComponentInstance&, limits: ComponentLimits) -> ComponentError {
    if inst.store_id != 0 || inst.bindings.members.len != 0 { return link_error("component instance already used"); }
    if s.engine_id != eng.engine_id { return link_error("store belongs to another engine"); }
    let empty: i64[0] = [];
    return link_component(eng, s.store_id, src, c, inst, limits, empty) { kind, target, scope, it =>
        execute_item(eng, s, c, kind, target, scope, it, H)
    };
}

// A reusable plan owns a snapshot of the host definitions. Keep its two
// backing arenas private to this plan for the duration of its lifetime.
root struct ComponentPre {
    component: Component&,
    host: ComponentLinker&,
    modules: i64[>..] = [],
    native_images: waot::ModuleImage[>..] = [],
    native_bytes: u8[>..] = [],
    native_order: i64[>..] = [],
    bundle_version: u8[>..] = [],
    limits: ComponentLimits = ComponentLimits {},
    engine_id: u64 = 0,
    core_instances: i64 = 0,
    memories: i64 = 0,
    tables: i64 = 0,
    compiled: bool = false,
    ready: bool = false,
}

fn compile_component(eng: wrt::Engine&, bytes: const u8[:],
    pre: ComponentPre&, limits: ComponentLimits = ComponentLimits {}) -> ComponentError {
    if pre.engine_id != 0 || pre.host.members.len != 0 { return link_error("component plan already used"); }
    if eng.engine_id == 0 { return link_error("component plan requires an initialized engine"); }
    pre.engine_id = eng.engine_id;
    pre.limits = limits;
    let c = &pre.component;
    let decoded = read_component(bytes, c, limits);
    if decoded.kind != ComponentErrorKind.None { return decoded; }
    return compile_decoded_modules(eng,pre);
}

fn compile_decoded_modules(eng: wrt::Engine&, pre: ComponentPre&) -> ComponentError {
    let c = &pre.component;
    pre.modules.resize(c.sections.len, -1);
    for i in c.sections.len {
        let sec = c.sections[i];
        if sec.id != 1 { continue; }
        let id, e = wrt::engine_compile_index(eng, c.bytes[sec.span.start..sec.span.end]);
        if !wtype::err_is_ok(e) { return runtime_error(e); }
        pre.modules[i] = id;
    }
    pre.compiled = true;
    return ComponentError {};
}

fn prelink_component(eng: wrt::Engine&, src: const ComponentLinker&, pre: ComponentPre&) -> ComponentError {
    if !pre.compiled || pre.engine_id != eng.engine_id { return link_error("component was not compiled by this engine"); }
    if pre.ready { return link_error("component plan already linked"); }
    var bindings = ComponentLinker {};
    var table = ResourceTable {};
    var inst = ComponentInstance { bindings: bindings, resources: table, .. };
    // Count actual instantiations, including repeated uses of one module
    // and nested components. Imported resources belong to their provider.
    pre.native_order.clear();
    var instances: i64 = 0;
    var memories: i64 = 0;
    var tables: i64 = 0;
    let err = link_component(eng, 0, src, pre.component, inst, pre.limits, pre.modules) { kind, target, scope, it =>
        if kind == 2 {
            instances += 1;
            let id = lookup(scope, CORE_MODULE, it.index);
            if pre.native_images.len != 0 {
                // Native module IDs are local to the plan, independent of
                // any interpreter modules registered on the same engine.
                if id < 0 || id >= pre.component.module_resources.len { return link_error("unknown native module"); }
                pre.native_order.push(id);
                memories += pre.component.module_resources[id].memories;
                tables += pre.component.module_resources[id].tables;
            } else if id >= 0 && id < eng.modules.len {
                memories += eng.modules[id].memories_len;
                tables += eng.modules[id].tables_len;
            }
        }
        plan_item(kind, target, scope, it)
    };
    if err.kind != ComponentErrorKind.None { return component_error(err.kind, err.message); }
    copy_linker(src, pre.host);
    pre.core_instances = instances;
    pre.memories = memories;
    pre.tables = tables;
    pre.ready = true;
    return ComponentError {};
}

fn prepare_component(eng: wrt::Engine&, src: const ComponentLinker&, bytes: const u8[:],
    pre: ComponentPre&, limits: ComponentLimits = ComponentLimits {}) -> ComponentError {
    let compiled = compile_component(eng, bytes, pre, limits);
    if compiled.kind != ComponentErrorKind.None { return compiled; }
    return prelink_component(eng, src, pre);
}

fn instantiate_prepared<H>(eng: wrt::Engine&, s: wrt::Store&, pre: const ComponentPre&, inst: ComponentInstance&) -> ComponentError {
    if !pre.ready { return link_error("component plan is not ready"); }
    if pre.engine_id != eng.engine_id || s.engine_id != eng.engine_id { return link_error("component plan and store require the same engine"); }
    if inst.store_id != 0 || inst.bindings.members.len != 0 { return link_error("component instance already used"); }
    if pre.native_images.len != 0 {
        let mapped = native_modules(eng,inst,pre.native_bytes,pre.native_images,pre.native_order);
        if mapped.kind != ComponentErrorKind.None { release_native(inst); return mapped; }
    }
    return link_component(eng, s.store_id, pre.host, pre.component, inst, pre.limits, pre.modules) { kind, target, scope, it =>
        execute_item(eng, s, pre.component, kind, target, scope, it, H)
    };
}
