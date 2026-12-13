namespace wcomp;

import std;
import types.types;
import component.error;
import component.resource;
import component.semver;
import component.reader;
import component.sections;
import component.validation_canon;

// Component primitive types have their wire opcode as ID. Zero denotes
// no result. Structured types are interned in the linker's own arena.
let BOOL: i64 = 0x7f;
let S8: i64 = 0x7e;
let U8: i64 = 0x7d;
let S16: i64 = 0x7c;
let U16: i64 = 0x7b;
let S32: i64 = 0x7a;
let U32: i64 = 0x79;
let S64: i64 = 0x78;
let U64: i64 = 0x77;
let F32: i64 = 0x76;
let F64: i64 = 0x75;
let CHAR: i64 = 0x74;
let STRING: i64 = 0x73;

struct ComponentVal {
    ty: i64 = 0,
    bits: u64 = 0,
}

struct RuntimeType {
    tag: u8,
    first: i64 = 0,
    end: i64 = 0,
    result: i64 = 0,
    declaration: i64 = -1,
    resource: u32 = 0,
}

struct TypeField {
    name: wtype::Span = wtype::Span {},
    ty: i64 = 0,
}

struct ComponentFunc {
    signature: i64,
    host: bool,
    address: u32,
    options: CanonOptions = CanonOptions {},
}

struct Binding {
    name: wtype::Span,
    group: i64,
    sort: u8,
    index: i64,
}

struct ComponentHostCall {
    id: u32,
    destructor: PendingDtor = PendingDtor {},
}

struct ResourceBinding {
    id: u32,
    name: wtype::Span,
    destructor: ResourceDestructor,
}

struct Adapter {
    op: u8 = 1,
    address: u32,
    target: i64,
    options: CanonOptions,
}

// Group zero contains host definitions. Instantiation copies them so that
// one linker can be reused with multiple Stores. Each instance retains its
// own resolved types, core function addresses and interface export groups.
root struct ComponentLinker {
    names: u8[>..] = [],
    members: Binding[>..] = [],
    groups: i64 = 0,
    types: RuntimeType[>..] = [],
    fields: TypeField[>..] = [],
    funcs: ComponentFunc[>..] = [],
    values: ComponentVal[>..] = [],
    resources: ResourceBinding[>..] = [],
}

// Each active canonical call owns one range of loans and transfers.
// Ownership changes become permanent when control passes to the callee.
// Loans remain active until it returns, including during reentrant calls.
struct Transfer {
    ty: u32,
    owner: u32,
    handle: u32,
    owned: bool,
    resident: bool,
}

root struct ComponentInstance {
    transfers: Transfer[>..] = [],
    bindings: ComponentLinker&,
    resources: ResourceTable&,
    store_id: u64 = 0,
    exports: i64 = -1,
    adapters: Adapter[>..] = [],
    call_depth: i64 = 0,
    error: ComponentError = ComponentError {},
}

fn link_error(msg: const u8[:]) -> ComponentError {
    return component_error(ComponentErrorKind.Link, msg);
}

fn canon_error(msg: const u8[:]) -> ComponentError {
    return component_error(ComponentErrorKind.CanonicalAbi, msg);
}

fn copy_linker(src: const ComponentLinker&, dst: ComponentLinker&) {
    dst.groups = src.groups;
    dst.names.append(src.names);
    dst.members.append(src.members);
    dst.types.append(src.types);
    dst.fields.append(src.fields);
    dst.funcs.append(src.funcs);
    dst.values.append(src.values);
    dst.resources.append(src.resources);
}

fn save_name(l: ComponentLinker&, text: const u8[:]) -> wtype::Span {
    let start = l.names.len;
    l.names.append(text);
    return wtype::Span { start: start, end: l.names.len };
}

fn member_name(l: const ComponentLinker&, id: i64) -> const u8[:] {
    let span = l.members[id].name;
    return l.names[span.start..span.end];
}

fn binding_index(l: const ComponentLinker&, group: i64, name: const u8[:], sort: u8, versions: bool = true) -> i64 {
    let fallback = versions && split_at(name, '@') < name.len;
    var best: i64 = -1;
    for i in l.members.len {
        let b = l.members[i];
        if b.group != group || (sort != 0 && b.sort != sort) { continue; }
        let key = member_name(l, i);
        if key == name { return i; }
        if fallback && wit_candidate(name, key, if best < 0 { "" } else { member_name(l, best) }) { best = i; }
    }
    return best;
}

fn new_bag(l: ComponentLinker&) -> i64 {
    l.groups += 1;
    return l.groups;
}

fn bind_member(l: ComponentLinker&, group: i64, name: const u8[:], sort: u8, index: i64) {
    let span = save_name(l, name);
    l.members.push(Binding { name: span, group: group, sort: sort, index: index });
}

fn linker_instance(l: ComponentLinker&, parent: i64, name: const u8[:]) -> i64 {
    let existing = binding_index(l, parent, name, 0, false);
    if existing >= 0 {
        if l.members[existing].sort != 5 { return -1; }
        return l.members[existing].index;
    }
    let group = new_bag(l);
    bind_member(l, parent, name, 5, group);
    return group;
}

// Keep record/variant labels in the identity. Function parameter labels
// are deliberately omitted because the component linker ignores them.
fn intern_type(l: ComponentLinker&, ty: RuntimeType) -> i64 {
    for i in l.types.len {
        let old = l.types[i];
        if old.tag != ty.tag || old.end-old.first != ty.end-ty.first || old.result != ty.result
            || old.resource != ty.resource || old.declaration != ty.declaration { continue; }
        var same = true;
        for j in ty.end-ty.first {
            let a = l.fields[old.first+j];
            let b = l.fields[ty.first+j];
            if a.ty != b.ty || l.names[a.name.start..a.name.end] != l.names[b.name.start..b.name.end] {
                same = false;
                break;
            }
        }
        if same {
            if ty.end > ty.first { l.fields.resize(ty.first, TypeField {}); }
            return 128+i;
        }
    }
    l.types.push(ty);
    return 127+l.types.len;
}

fn function_type(l: ComponentLinker&, params: const i64[:], result: i64, asynchronous: bool = false) -> i64 {
    let start = l.fields.len;
    for p in params { l.fields.push(TypeField { ty: p, .. }); }
    return intern_type(l, RuntimeType { tag: if asynchronous { 0x43 } else { 0x40 },
        first: start, end: l.fields.len, result: result, .. });
}

fn linker_func(l: ComponentLinker&, group: i64, name: const u8[:], params: const i64[:], result: i64,
    callback: u32, asynchronous: bool = false) -> ComponentError {
    if group < 0 || group > l.groups { return link_error("unknown parent instance"); }
    if binding_index(l, group, name, 0, false) >= 0 { return link_error("duplicate component definition"); }
    let sig = function_type(l, params, result, asynchronous);
    bind_member(l, group, name, 1, l.funcs.len);
    l.funcs.push(ComponentFunc { signature: sig, address: callback, host: true, .. });
    return ComponentError {};
}

fn get_func(inst: const ComponentInstance&, name: const u8[:], interface: const u8[:] = "") -> i64, ComponentError {
    var msg: u8[>..] = [];
    var group = inst.exports;
    if group < 0 { return -1, link_error("component instance is not initialized"); }
    if interface.len > 0 {
        let idx = binding_index(inst.bindings, group, interface, 5);
        if idx < 0 {
            format(msg, "unknown exported instance '", interface, "'");
            return -1, link_error(msg);
        }
        group = inst.bindings.members[idx].index;
    }
    let id = binding_index(inst.bindings, group, name, 1);
    if id >= 0 { return inst.bindings.members[id].index, ComponentError {}; }
    if interface.len > 0 { format(msg, "unknown function '", name, "' on exported interface '", interface, "'"); }
    else { format(msg, "unknown exported function '", name, "'"); }
    return -1, link_error(msg);
}

fn linker_resource(l: ComponentLinker&, group: i64, name: const u8[:], id: u32,
    destructor: ResourceDestructor = ResourceDestructor {}) -> ComponentError {
    if group < 0 || group > l.groups { return link_error("unknown parent instance"); }
    if binding_index(l, group, name, 0, false) >= 0 { return link_error("duplicate component definition"); }
    let ty = intern_type(l, RuntimeType { tag: 0x3f, resource: id, .. });
    bind_member(l, group, name, 3, ty);
    l.resources.push(ResourceBinding { id: id, name: l.members[l.members.len-1].name, destructor: destructor });
    return ComponentError {};
}

fn handle_type(l: ComponentLinker&, resource: u32, owned: bool) -> i64 {
    return intern_type(l, RuntimeType { tag: if owned { 0x69 } else { 0x68 }, resource: resource, .. });
}
