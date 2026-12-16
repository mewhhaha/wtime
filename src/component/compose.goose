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
    named: bool = false,
    label: wtype::Span = wtype::Span { 0,0 },
    raw: wtype::Span,
    inputs: wtype::Span,
    outputs: wtype::Span,
    instance: i64 = -1,
    position: i64 = -1,
    reachable: bool = false,
}

root struct Composer {
    root_id: i64 = 0,
    limits: ComponentLimits = ComponentLimits {},
    names: u8[>..] = [],
    raw: u8[>..] = [],
    children: ChildComponent[>..] = [],
    inputs: SocketPort[>..] = [],
    outputs: SocketPort[>..] = [],
    order: i64[>..] = [],
}

fn add_component(g: Composer&, raw: const u8[:]) -> wtype::Error {
    let limits = g.limits;
    if raw.len > limits.max_component_bytes-g.raw.len || g.children.len >= limits.max_sections {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit,"component composition exceeds limits");
    }
    var c = Component {};
    let e = decode_and_validate(raw,c,limits);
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

fn child_name(g: const Composer&, id: i64) -> const u8[:] {
    let span = g.children[id].label;
    return g.names[span.start..span.end];
}

fn lookup_child(g: const Composer&, name: const u8[:]) -> i64 {
    for node,i in g.children {
        if node.named && child_name(g,i) == name { return i; }
    }
    return -1;
}

fn unknown_child(name: const u8[:]) -> wtype::Error {
    var msg: u8[>..] = [];
    format(msg,"unknown component '",name,"' in composer");
    return wtype::err_new(wtype::ErrorKind.Link,msg);
}

fn add_named_component(g: Composer&, name: const u8[:], raw: const u8[:]) -> wtype::Error {
    if lookup_child(g,name) >= 0 {
        var msg: u8[>..] = [];
        format(msg,"duplicate component name '",name,"' in composer");
        return wtype::err_new(wtype::ErrorKind.Link,msg);
    }
    let id = g.children.len;
    let err = add_component(g,raw);
    if !wtype::err_is_ok(err) { return err; }
    let start = g.names.len;
    g.names.append(name);
    g.children[id].label = wtype::Span { start,g.names.len };
    g.children[id].named = true;
    return wtype::err_ok();
}

fn set_root(g: Composer&, name: const u8[:]) -> wtype::Error {
    let id = lookup_child(g,name);
    if id < 0 { return unknown_child(name); }
    g.root_id = id;
    return wtype::err_ok();
}

fn wire(g: Composer&, consumer: const u8[:], input: const u8[:],
    provider: const u8[:], output: const u8[:]) -> wtype::Error {
    let src = lookup_child(g,consumer);
    if src < 0 { return unknown_child(consumer); }
    let dst = lookup_child(g,provider);
    if dst < 0 { return unknown_child(provider); }
    var msg: u8[>..] = [];
    if src == dst {
        format(msg,"component '",consumer,"' cannot wire an import to itself");
    } else {
        let i = match_port(g,g.inputs,g.children[src].inputs,input,0);
        if i < 0 {
            format(msg,"component '",consumer,"' has no import matching '",input,"'");
        } else if g.inputs[i].sort >= 128 {
            format(msg,"cannot wire core-sort import '",port_name(g,g.inputs[i]),"' across component composition boundary");
        } else {
            let sort = g.inputs[i].sort;
            let j = match_port(g,g.outputs,g.children[dst].outputs,output,sort);
            if j >= 0 {
                g.inputs[i].wired = j;
                return wtype::err_ok();
            }
            let kind = if sort == 1 { "Func" } else if sort == 2 { "Value" } else if sort == 3 { "Type" }
                else if sort == 4 { "Component" } else { "Instance" };
            format(msg,"component '",provider,"' has no ",kind," export matching '",output,"'");
        }
    }
    return wtype::err_new(wtype::ErrorKind.Link,msg);
}

fn plug_ports(g: Composer&, consumer: i64, provider: i64) -> i64 {
    let span = g.children[consumer].inputs;
    var count: i64 = 0;
    for i in span.start..span.end {
        let p = g.inputs[i];
        if p.wired >= 0 || p.sort >= 128 { continue; }
        let target = match_port(g,g.outputs,g.children[provider].outputs,port_name(g,p),p.sort);
        if target >= 0 {
            g.inputs[i].wired = target;
            count += 1;
        }
    }
    return count;
}

fn plug(g: Composer&, consumer: const u8[:], provider: const u8[:]) -> i64, wtype::Error {
    let src = lookup_child(g,consumer);
    if src < 0 { return 0,unknown_child(consumer); }
    let dst = lookup_child(g,provider);
    if dst < 0 { return 0,unknown_child(provider); }
    if src == dst {
        var msg: u8[>..] = [];
        format(msg,"component '",consumer,"' cannot plug into itself");
        return 0,wtype::err_new(wtype::ErrorKind.Link,msg);
    }
    return plug_ports(g,src,dst),wtype::err_ok();
}

fn chain_interface(g: Composer&, name: const u8[:], stages: const u8[:][:]) -> wtype::Error {
    if stages.len < 2 { return wtype::err_new(wtype::ErrorKind.Link,"chain_interface requires at least 2 component stages"); }
    for i in 1..stages.len {
        let err = wire(g,stages[i-1],name,stages[i],name);
        if !wtype::err_is_ok(err) { return err; }
    }
    return wtype::err_ok();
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
        if plug_ports(g,id,provider) > 0 { wired = true; }
    }
    return wired;
}

// Use registration order to break ties. A provider with several ports
// feeding a single child contributes one dependency per connected port.
fn ready_push(q: i64[>..]&, id: i64) {
    var i = q.len;
    q.push(id);
    while i > 0 {
        let parent = (i-1)/2;
        if q[parent] < id { break; }
        q[i] = q[parent];
        i = parent;
    }
    q[i] = id;
}

fn ready_pop(q: i64[>..]&) -> i64 {
    let first = q[0];
    let last = q.pop();
    if q.len == 0 { return first; }
    var i: i64 = 0;
    while i*2+1 < q.len {
        var j = i*2+1;
        if j+1 < q.len && q[j+1] < q[j] { j += 1; }
        if q[j] >= last { break; }
        q[i] = q[j];
        i = j;
    }
    q[i] = last;
    return first;
}

fn order_components(g: Composer&) -> wtype::Error {
    let n = g.children.len;
    if n == 0 { return wtype::err_new(wtype::ErrorKind.Link,"ComponentComposer has no components registered"); }
    g.order.clear();
    var first: i64[>..] = [];
    var next: i64[>..] = [];
    var needs: i64[>..] = [];
    var ready: i64[>..] = [];
    first.resize(n,-1);
    next.resize(g.inputs.len,-1);
    needs.resize(n,0);
    for p,i in g.inputs {
        if p.wired < 0 { continue; }
        let id = g.outputs[p.wired].owner;
        needs[p.owner] += 1;
        next[i] = first[id];
        first[id] = i;
    }
    for i in n {
        g.children[i].reachable = i == g.root_id;
        g.children[i].position = -1;
        if needs[i] == 0 { ready_push(ready,i); }
    }
    while ready.len != 0 {
        let id = ready_pop(ready);
        g.order.push(id);
        var edge = first[id];
        while edge >= 0 {
            let user = g.inputs[edge].owner;
            needs[user] -= 1;
            if needs[user] == 0 { ready_push(ready,user); }
            edge = next[edge];
        }
    }
    // Even disconnected cycles are invalid. Only prune after checking.
    if g.order.len != n {
        var msg: u8[>..] = [];
        msg.append("dependency cycle detected among composed components: ");
        var sep = false;
        for i in n {
            if needs[i] == 0 { continue; }
            if sep { msg.append(" -> "); }
            msg.append(child_name(g,i));
            sep = true;
        }
        g.order.clear();
        return wtype::err_new(wtype::ErrorKind.Link,msg);
    }
    for i in n {
        let id = g.order[n-1-i];
        if !g.children[id].reachable { continue; }
        let span = g.children[id].inputs;
        for j in span.start..span.end {
            let edge = g.inputs[j].wired;
            if edge >= 0 { g.children[g.outputs[edge].owner].reachable = true; }
        }
    }
    var kept: i64 = 0;
    for i in n {
        let id = g.order[i];
        if g.children[id].reachable {
            g.children[id].position = kept;
            g.order[kept] = id;
            kept += 1;
        }
    }
    g.order.resize(kept,0);
    return wtype::err_ok();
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
                        let err = decode_component(g.raw[raw.start..raw.end],c,g.limits);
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
    let ordered = order_components(g);
    if !wtype::err_is_ok(ordered) { return ordered; }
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
    let exports = g.children[g.root_id].outputs;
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
    return decode_and_validate(out,c,g.limits);
}

// A plan owns its ordered names so a caller can rewire and reuse the
// composer while retaining the metadata for an earlier binary.
root struct ComposedComponentPlan {
    bytes: u8[>..] = [],
    names: u8[>..] = [],
    ordered_components: wtype::Span[>..] = [],
}

fn compose_plan(g: Composer&, plan: ComposedComponentPlan&) -> wtype::Error {
    plan.names.clear();
    plan.ordered_components.clear();
    let err = compose_bytes(g,plan.bytes);
    if !wtype::err_is_ok(err) { plan.bytes.clear(); return err; }
    for id in g.order {
        let start = plan.names.len;
        plan.names.append(child_name(g,id));
        plan.ordered_components.push(wtype::Span { start,plan.names.len });
    }
    return wtype::err_ok();
}
