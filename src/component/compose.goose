namespace wcomp;

import std;
import types.error;
import types.types;
import component.binary;
import component.reader;
import component.sections;
import component.encode;
import component.compose_types;
import component.semver;

// A component keeps its original bytes. Only the outer imports and exports
// participate in composition. All names below index the same byte pool.
struct SocketPort {
    owner: i64,
    name: CompName,
    sort: u8,
    desc: CompDescriptor = CompDescriptor {},
    wired: i64 = -1,
    index: i64 = -1,
}

struct ChildComponent {
    raw: wtype::Span,
    inputs: wtype::Span,
    outputs: wtype::Span,
    instance: i64 = -1,
    position: i64 = -1,
    reachable: bool = false,
}

root struct Composer {
    raw: u8[>..] = [],
    children: ChildComponent[>..] = [],
    inputs: SocketPort[>..] = [],
    outputs: SocketPort[>..] = [],
    order: i64[>..] = [],
}

fn add_component(g: Composer&, raw: const u8[:]) -> wtype::Error {
    let limits = ComponentLimits {};
    if raw.len > limits.max_component_bytes-g.raw.len || g.children.len >= limits.max_sections {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"component composition exceeds limits");
    }
    var c = Component {};
    let e = decode_and_validate(raw,c);
    if !wtype::err_is_ok(e) { return e; }
    let base = g.raw.len;
    let id = g.children.len;
    let first_in = g.inputs.len;
    let first_out = g.outputs.len;
    g.raw.append(raw);
    var i: i64 = 0;
    while i < c.sections.len {
        let sec = c.sections[i];
        i = sec.next;
        if sec.id != 10 && sec.id != 11 { continue; }
        var j = sec.first;
        while j < sec.end {
            let item = c.items[j];
            j = item.next;
            var name = item.name;
            name.span.start += base;
            name.span.end += base;
            if sec.id == 10 {
                g.inputs.push(SocketPort { owner: id, name: name, sort: item.desc.sort, desc: item.desc, .. });
            } else {
                g.outputs.push(SocketPort { owner: id, name: name, sort: item.sort, .. });
            }
        }
    }
    g.children.push(ChildComponent { raw: wtype::Span { base,g.raw.len },
        inputs: wtype::Span { first_in,g.inputs.len }, outputs: wtype::Span { first_out,g.outputs.len }, .. });
    return wtype::err_ok();
}

fn port_name(g: const Composer&, p: SocketPort) -> const u8[:] {
    return g.raw[p.name.span.start..p.name.span.end];
}

fn match_port(g: const Composer&, ports: const SocketPort[:], span: wtype::Span, name: const u8[:], sort: u8) -> i64 {
    var fallback: i64 = -1;
    let versioned = split_at(name,'@') != name.len;
    for i in span.start..span.end {
        let p = ports[i];
        if sort != 0 && p.sort != sort { continue; }
        let key = port_name(g,p);
        if key == name { return i; }
        if fallback < 0 && versioned && wit_candidate(name,key,"") { fallback = i; }
    }
    return fallback;
}

// CLI dependencies are supplied consumer first. A named plug connects
// just one interface. An unnamed plug fills every still-open matching port.
fn plug_component(g: Composer&, requested: const u8[:]) -> bool {
    let provider = g.children.len-1;
    let span = g.children[provider].outputs;
    var wired = false;
    for id in provider {
        let imports = g.children[id].inputs;
        if requested.len > 0 {
            let j = match_port(g,g.inputs,imports,requested,0);
            if j < 0 || g.inputs[j].sort >= 128 { continue; }
            let target = match_port(g,g.outputs,span,requested,g.inputs[j].sort);
            if target < 0 { continue; }
            g.inputs[j].wired = target;
            return true;
        }
        for j in imports.start..imports.end {
            let p = g.inputs[j];
            if p.wired >= 0 || p.sort >= 128 { continue; }
            let target = match_port(g,g.outputs,span,port_name(g,p),p.sort);
            if target >= 0 {
                g.inputs[j].wired = target;
                wired = true;
            }
        }
    }
    return wired;
}

// Mark reachable nodes, then select the earliest ready provider. Edges
// always point to later CLI arguments, so reachability takes one pass.
fn order_components(g: Composer&) -> bool {
    if g.children.len == 0 { return false; }
    g.order.clear();
    for i in g.children.len {
        g.children[i].reachable = i == 0;
        g.children[i].position = -1;
    }
    for p in g.inputs {
        if p.wired >= 0 && g.children[p.owner].reachable { g.children[g.outputs[p.wired].owner].reachable = true; }
    }
    while g.children[0].position < 0 {
        var next: i64 = -1;
        for node,i in g.children {
            if !node.reachable || node.position >= 0 { continue; }
            var ready = true;
            for k in node.inputs.start..node.inputs.end {
                let t = g.inputs[k].wired;
                if t >= 0 && g.children[g.outputs[t].owner].position < 0 { ready = false; break; }
            }
            if ready { next = i; break; }
        }
        if next < 0 { return false; }
        g.children[next].position = g.order.len;
        g.order.push(next);
    }
    return true;
}

fn port_label(g: const Composer&, out: u8[>..]&, p: SocketPort, external: bool) {
    if external { out.push(if p.name.qualified { 1 } else { 0 }); }
    let name = port_name(g,p);
    emit_index(out,name.len);
    out.append(name);
}

// The nested components retain their full instance signatures. Hoist one
// empty instance descriptor for external interfaces, then resource bounds.
fn wrapper_imports(g: Composer&, out: u8[>..]&, indices: i64[:]) -> wtype::Error {
    var seen: i64[>..] = [];
    var data: u8[>..] = [];
    var external: i64[>..] = [];
    external.resize(g.inputs.len,-1);
    var c = Component {};
    var types: SourceType[>..] = [];
    var empty_component: i64 = -1;
    var empty_module: i64 = -1;
    for pass in 3 {
        data.clear();
        var count: i64 = 0;
        for id in g.order {
            let span = g.children[id].inputs;
            var indexed = false;
            for j in span.start..span.end {
                let p = g.inputs[j];
                if p.wired >= 0 { continue; }
                let phase: i64 = if p.sort == 5 { 0 } else if p.sort == 3 && p.desc.flags == 1 { 1 } else { 2 };
                if pass != phase { continue; }
                var existing: i64 = -1;
                for k in seen {
                    if g.inputs[k].sort == p.sort && port_name(g,g.inputs[k]) == port_name(g,p) {
                        existing = g.inputs[k].index;
                        break;
                    }
                }
                if existing >= 0 { g.inputs[j].index = existing; external[j] = existing; continue; }
                if pass == 0 && count == 0 {
                    wrapper_section(out,7,1,"\x42\x00");
                    indices[3] += 1;
                }
                var desc = p.desc;
                if pass < 2 { desc.index = 0; }
                else if p.sort == 4 {
                    if empty_component < 0 {
                        wrapper_section(out,7,1,"\x41\x00");
                        empty_component = indices[3];
                        indices[3] += 1;
                    }
                    desc.index = empty_component;
                } else if p.sort == CORE_MODULE {
                    if empty_module < 0 {
                        wrapper_section(out,3,1,"\x50\x00");
                        empty_module = indices[CORE_TYPE];
                        indices[CORE_TYPE] += 1;
                    }
                    desc.index = empty_module;
                } else if desc.index >= 0 {
                    if !indexed {
                        let raw = g.children[id].raw;
                        let err = decode_component(g.raw[raw.start..raw.end],c);
                        if !wtype::err_is_ok(err) { return err; }
                        index_types(c,span.start,external,types);
                        indexed = true;
                    }
                    // Each external descriptor gets its own lifted type graph.
                    for k in types.len { types[k].mapped = -1; }
                    desc.index = lift_import_type(c,types,desc.index,indices[3],out,data,0);
                    if desc.index == -2 {
                        var msg: u8[>..] = [];
                        msg.append("cannot hoist local concrete resource definition from '");
                        if id == 0 { msg.append("socket"); }
                        else { format(msg,"plug-",id-1); }
                        msg.push(39);
                        return wtype::err_new(wtype::ErrorKind.Link,msg);
                    }
                    if desc.index < 0 {
                        return wtype::err_new(wtype::ErrorKind.Link,"unsupported external import in component composition");
                    }
                }
                port_label(g,data,p,true);
                emit_desc(data,desc);
                if pass == 2 {
                    wrapper_section(out,10,1,data);
                    data.clear();
                }
                external[j] = indices[p.sort];
                g.inputs[j].index = indices[p.sort];
                indices[p.sort] += 1;
                seen.push(j);
                count += 1;
            }
        }
        if pass < 2 { wrapper_section(out,10,count,data); }
    }
    return wtype::err_ok();
}

fn wrapper_alias(g: const Composer&, aliases: u8[>..]&, p: SocketPort) {
    emit_sort(aliases,p.sort);
    aliases.push(0);
    emit_index(aliases,g.children[p.owner].instance);
    port_label(g,aliases,p,false);
}

fn compose_bytes(g: Composer&, out: u8[>..]&) -> wtype::Error {
    if !order_components(g) { return wtype::err_new(wtype::ErrorKind.Link,"invalid component dependency graph"); }
    out.clear();
    out.append("\x00asm\x0d\x00\x01\x00");
    for id in g.order {
        let span = g.children[id].raw;
        out.push(4);
        emit_index(out,span.end-span.start);
        out.append(g.raw[span.start..span.end]);
    }
    var indices: i64[>..] = [];
    indices.resize(256,0);
    indices[4] = g.order.len;
    let imports = wrapper_imports(g,out,indices);
    if !wtype::err_is_ok(imports) { return imports; }
    for i in g.outputs.len { g.outputs[i].index = -1; }
    var aliases: u8[>..] = [];
    var data: u8[>..] = [];
    for id in g.order {
        let node = g.children[id];
        aliases.clear();
        data.clear();
        data.push(0);
        emit_index(data,node.position);
        emit_index(data,node.inputs.end-node.inputs.start);
        var count: i64 = 0;
        for i in node.inputs.start..node.inputs.end {
            let p = g.inputs[i];
            var idx = p.index;
            if p.wired >= 0 {
                idx = g.outputs[p.wired].index;
                if idx < 0 {
                    wrapper_alias(g,aliases,g.outputs[p.wired]);
                    count += 1;
                    idx = indices[p.sort];
                    indices[p.sort] += 1;
                    g.outputs[p.wired].index = idx;
                }
            }
            port_label(g,data,p,false);
            emit_sort(data,p.sort);
            emit_index(data,idx);
        }
        wrapper_section(out,6,count,aliases);
        wrapper_section(out,5,1,data);
        g.children[id].instance = indices[5];
        indices[5] += 1;
    }
    aliases.clear();
    data.clear();
    let exports = g.children[0].outputs;
    for i in exports.start..exports.end {
        let p = g.outputs[i];
        if p.sort >= 128 { return wtype::err_new(wtype::ErrorKind.Link,"cannot re-export core sort"); }
        wrapper_alias(g,aliases,p);
        port_label(g,data,p,true);
        emit_sort(data,p.sort);
        emit_index(data,indices[p.sort]);
        indices[p.sort] += 1;
        data.push(0);
    }
    wrapper_section(out,6,exports.end-exports.start,aliases);
    wrapper_section(out,11,exports.end-exports.start,data);
    var c = Component {};
    return decode_and_validate(out,c);
}
