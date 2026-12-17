import component.instance;
import component.sections;
import component.resource;
import component.transfers;
import std;
import dictionary;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.budget;
import runtime.exec;
import component.error;
import component.linker;
import component.canonical;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("component execution: ", label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn host(calls: i64&, id: u32, params: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    calls += 1;
    if id == 1 { check(params.len == 0, "init arguments"); }
    else if id == 2 || id == 3 {
        check(params.len == (if id == 2 { 2 } else { 1 }), "host arity");
        for p in params { check(p.ty == wcomp::U32, "host argument type"); }
        result.ty = wcomp::U32;
        result.bits = if id == 2 { params[0].bits + params[1].bits } else { params[0].bits*2 };
    } else { return wcomp::link_error("unexpected host call"); }
    return wcomp::ComponentError {};
}

// Host and guest resource transfer scenarios from component_model.rs.
struct HostState {
    resource: u32,
    child: u32,
    payload: u32,
    own: i64 = 0,
    borrow: i64 = 0,
    sibling: wcomp::ResourceHandle = wcomp::ResourceHandle {},
    drops: i64 = 0,
    lends: i64 = 0,
}

recursive fn resources_host(state: HostState&, t: wcomp::ResourceTable&, event: wcomp::ComponentHostCall,
    params: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    let dtor = event.destructor;
    if event.id == 4 {
        let handle, made = wcomp::new_host_own(t, state.resource, 7, 99);
        success(made);
        result.ty = state.own;
        result.bits = handle.table_id as u64;
    } else if event.id == 5 {
        check(params.len == 1 && params[0].ty == state.borrow, "borrowed token");
        let handle = params[0].bits as u32;
        let count, e = wcomp::num_lends(t, handle);
        success(e);
        check(count == 1, "token held for host call");
        let _, blocked = wcomp::drop_handle(t, state.resource, handle);
        check(blocked.kind == wcomp::ComponentErrorKind.Resource, "drop trapped during observation");
        let key, found = wcomp::get_payload(t, state.resource, handle, 7);
        success(found);
        state.lends += 1;
        result.ty = wcomp::U32;
        result.bits = key;
    } else if event.id == 6 {
        check(dtor.payload.key == 99 && t.handles.count == 0, "drop after release");
        state.drops += 1;
    } else if event.id == 7 {
        check(dtor.payload.key == 1 || dtor.payload.key == 10, "parent payload");
        check(t.handles.count == 1+state.drops/2, "parent removed before callback");
        let _, allocated = wcomp::new_host_own(t, state.child, 7, 999);
        success(allocated);
        state.drops += 1;
        let sibling, dropped = wcomp::drop_handle(t, state.child, state.sibling.table_id);
        success(dropped);
        check(sibling.callback.id == 8 && sibling.payload.key == dtor.payload.key*2, "nested sibling release");
        let nested = wcomp::take_destructor(sibling) { inner, args, out =>
            resources_host(state, t, inner, args, out)
        };
        success(nested);
    } else if event.id == 8 {
        check(state.drops % 2 == 1 && t.handles.count == 1+state.drops/2, "child callback after removal");
        state.drops += 1;
    } else if dtor.callback.kind == wcomp::DestructorKind.Payload {
        check(dtor.payload.key == 777 && t.handles.count == 2, "payload release can inspect table");
        state.drops += 1;
    } else { return wcomp::resource_error("unexpected resource callback"); }
    return wcomp::ComponentError {};
}

// Each closure specializes the entire component interpreter in goosew.
// Share the host call sites across the resource lifetime scenarios.
fn call_resource_host(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&, state: HostState&,
    name: const u8[:], args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    return wcomp::call_interface(eng,s,inst,"",name,args,result) { event, params, out =>
        resources_host(state, inst.resources, event, params, out)
    };
}

fn drop_with_host(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&, state: HostState&,
    handle: wcomp::ResourceHandle) -> wcomp::ComponentError {
    return wcomp::drop_resource(eng,s,inst,handle) { event, params, out =>
        resources_host(state, inst.resources, event, params, out)
    };
}

fn exercise_resources(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&, test: const u8[:], state: HostState&) {
    let none: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    if test == "reentrant" {
        for j in 2 {
            let key: u64 = if j == 0 { 1 } else { 10 };
            let parent, created = wcomp::new_host_own(inst.resources, state.resource, 7, key);
            success(created);
            let sibling, child = wcomp::new_host_own(inst.resources, state.child, 7, 2*key);
            success(child);
            state.sibling = sibling;
            if j == 0 {
                let dropped = drop_with_host(eng,s,inst,state,parent);
                success(dropped);
            } else {
                let argv: wcomp::ComponentVal[1] = [wcomp::ComponentVal { ty: state.own, bits: parent.table_id as u64, .. }];
                let e = call_resource_host(eng,s,inst,state,"drop-via-guest", argv,result);
                success(e);
                check(result.ty == 0, "resource drop returns no result");
            }
            check(state.drops == 2*(j+1) && inst.resources.handles.count == j+1, "reentrant replacements");
        }
        let payload, made = wcomp::new_host_own(inst.resources, state.payload, 7, 777);
        success(made);
        let release = drop_with_host(eng,s,inst,state,payload);
        success(release);
        check(state.drops == 5, "payload-only destructor");
    } else {
        for j in 2 {
            let name = if test == "token" { "go" } else if j == 0 { "test" } else { "last-dropped" };
            let e = call_resource_host(eng,s,inst,state,name, none,result);
            success(e);
            check(result.ty == wcomp::U32 && result.bits == (if test == "token" { 99 } else { 555 }), "resource result");
            check(inst.resources.handles.count == 0, "resource lifetime");
            if test == "token" { check(state.lends == j+1 && state.drops == j+1, "token callback count"); }
        }
    }
    check(inst.transfers.len == 0 && s.stack.len == 0 && s.frames.len == 0, "resource call scopes released");
}

// Keep one specialization of the component interpreter for this host.
// Repeating the callback at each call site exhausts the bootstrap
// compiler's stack as the interpreter grows.
fn call_with_host(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&, calls: i64&,
    iface: const u8[:], name: const u8[:], args: const wcomp::ComponentVal[:],
    result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    return wcomp::call_interface(eng,s,inst,iface,name,args,result) { event, params, out =>
        host(calls,event.id,params,out)
    };
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var bindings = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: resources, .. };
    var l = wcomp::ComponentLinker {};
    let input = args();
    var bytes: u8[>..] = [];
    if input.len != 3 || !read_file(input[1], bytes) { exit(2); }
    let test = input[2];
    let unit: i64[0] = [];
    let pair: i64[2] = [wcomp::U32, wcomp::U32];
    let one: i64[1] = [wcomp::U32];
    if test == "start" || test == "sync" || test == "exact" || test == "nonexact" {
        let name = if test == "start" { "init" } else if test == "sync" { "ping" } else { "host:fn/f@0.2.0" };
        success(wcomp::linker_func(l, 0, name, unit, 0, 1));
    } else if test == "semver" || test == "incompatible" {
        let group = wcomp::linker_instance(l, 0, "demo:calc/ops@0.2.0");
        success(wcomp::linker_func(l, group, "add", pair, wcomp::U32, 2));
    } else if test == "bad" || test == "good" {
        let group = wcomp::linker_instance(l, 0, "demo:math/calc@0.1.0");
        if test == "bad" {
            let wrong: i64[1] = [wcomp::U64];
            success(wcomp::linker_func(l, group, "add", wrong, wcomp::U64, 2));
        } else { success(wcomp::linker_func(l, group, "add", pair, wcomp::U32, 2)); }
    } else if test == "kind" {
        let group = wcomp::linker_instance(l, 0, "host:wrap/bag@0.2.0");
        success(wcomp::linker_func(l, group, "demo:pkg/item@0.2.0", pair, wcomp::U32, 2));
        let _ = wcomp::linker_instance(l, group, "demo:pkg/item@0.2.12");
    } else if test == "diamond" {
        let group = wcomp::linker_instance(l, 0, "demo:host/base@0.1.0");
        success(wcomp::linker_func(l, group, "op", one, wcomp::U32, 3));
    }

    var state = HostState { resource: wcomp::fresh_resource_type_id(), child: wcomp::fresh_resource_type_id(), payload: wcomp::fresh_resource_type_id(), .. };
    if test == "token" || test == "reentrant" {
        let token = test == "token";
        success(wcomp::linker_resource(l, 0, if token { "token" } else { "parent" }, state.resource,
            wcomp::ResourceDestructor { kind: wcomp::DestructorKind.Host, id: if token { 6 } else { 7 }, .. }));
        state.own = wcomp::handle_type(l, state.resource, true);
        state.borrow = wcomp::handle_type(l, state.resource, false);
        if token {
            let borrowed: i64[1] = [state.borrow];
            success(wcomp::linker_func(l, 0, "make-token", unit, state.own, 4));
            success(wcomp::linker_func(l, 0, "observe-token", borrowed, wcomp::U32, 5));
        } else {
            success(wcomp::linker_resource(l, 0, "payload-only", state.payload));
            success(wcomp::linker_resource(l, 0, "child", state.child,
                wcomp::ResourceDestructor { kind: wcomp::DestructorKind.Host, id: 8, .. }));
        }
    }
    var calls: i64 = 0;
    wrt::store_define_link(s, "env", "add", wrt::ExternVal { addr: 9000, .. });
    if test == "spin" { wrt::set_execution_limits(s,wrt::ExecutionLimits { has_fuel: true, fuel: 50, .. }); }
    var component = wcomp::Component {};
    var snapshot = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component, host: snapshot, .. };
    let prepared = wcomp::prepare_component(eng, l, bytes, plan);
    let count = eng.modules.len;
    if prepared.kind == wcomp::ComponentErrorKind.None {
        for round in 2 {
            var next = wrt::Store {};
            wrt::store_init(next, eng);
            var fresh = wcomp::ComponentLinker {};
            var table = wcomp::ResourceTable {};
            var copy = wcomp::ComponentInstance { bindings: fresh, resources: table, .. };
            var invoked: i64 = 0;
            success(wcomp::instantiate_prepared(eng, next, plan, copy) { event, params, out => host(invoked,event.id,params,out) });
            check(invoked == (if test == "start" { 1 } else { 0 }), "prepared start count");
            check(eng.modules.len == count && next.store_id == copy.store_id, "reuse compiled modules with a fresh Store");
        }
    }
    let failure = wcomp::instantiate_component(eng, s, l, bytes, inst) { event, params, out => host(calls, event.id, params, out) };
    check(prepared.kind == failure.kind && prepared.message == failure.message, "prepared and direct link diagnostics");
    let sentinel, found = wrt::store_lookup_link(s, "env", "add");
    check(found && sentinel.addr == 9000 && s.links.len == 1 && s.scope == 0, "isolated core linker");
    if test == "bad" || test == "missing" || test == "incompatible" || test == "nonexact" || test == "sync" {
        check(failure.kind == wcomp::ComponentErrorKind.Link && inst.exports == -1, "expected link failure");
        if test == "nonexact" { check(failure.message == "missing component import 'nested:fn/f@0.2.12'", "nested import diagnostic"); }
        return;
    }
    success(failure);
    if test == "token" || test == "reentrant" || test == "guest-drop" {
        exercise_resources(eng, s, inst, test, state);
        return;
    }
    check(calls == (if test == "start" { 1 } else { 0 }), "start count");
    if test == "start" || test == "good" || test == "exact" { return; }
    var result = wcomp::ComponentVal {};
    if test == "spin" {
        let n = wcomp::ComponentVal { ty: wcomp::U32, bits: 100000, .. };
        let e = call_with_host(eng,s,inst,calls,"","spin",[n],result);
        check(e.kind == wcomp::ComponentErrorKind.Runtime && e.message == "out of fuel", "component fuel trap");
        check(s.frames.len == 0 && s.stack.len == 0 && inst.call_depth == 0 && s.budget.fuel == 0, "fuel unwind");
        wrt::set_execution_limits(s,wrt::ExecutionLimits { has_fuel: true, fuel: 50, .. });
        let small = wcomp::ComponentVal { ty: wcomp::U32, bits: 10, .. };
        let ok = call_with_host(eng,s,inst,calls,"","spin",[small],result);
        success(ok);
        check(result.ty == wcomp::U32 && result.bits == 0, "replenished component fuel");
        return;
    }
    var argv: wcomp::ComponentVal[>..] = [];
    let iface = if test == "add" { "demo:math/ops@0.1.0" }
        else if test == "semver" { "demo:calc/out@0.2.0" }
        else if test == "chain" { "demo:pipe/api@0.1.0" }
        else if test == "diamond" { "demo:app/out@0.1.0" } else { "" };
    let name = if test == "add" { "add" } else if test == "semver" { "compute" } else if test == "inc" { "inc" }
        else if test == "kind" { "call" } else { "op" };
    if test == "inc" || test == "chain" || test == "diamond" {
        argv.push(wcomp::ComponentVal { ty: wcomp::U32, bits: if test == "inc" { 41 } else { 25 }, .. });
    } else {
        argv.push(wcomp::ComponentVal { ty: wcomp::U32, bits: 19, .. });
        argv.push(wcomp::ComponentVal { ty: wcomp::U32, bits: 23, .. });
    }
    if test == "semver" {
        let _, err = wcomp::get_func(inst, name, "demo:calc/out@0.3.0");
        check(err.kind == wcomp::ComponentErrorKind.Link, "incompatible exported interface");
    }
    let e = call_with_host(eng,s,inst,calls,iface,name,argv,result);
    success(e);
    check(result.ty == wcomp::U32 && result.bits == (if test == "diamond" { 53 } else { 42 }), "result");
    check(calls == (if test == "semver" || test == "kind" || test == "diamond" { 1 } else { 0 }), "host call count");
    check(s.stack.len == 0 && s.frames.len == 0 && inst.call_depth == 0, "guest stacks restored");
}
