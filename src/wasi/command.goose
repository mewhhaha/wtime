namespace wwasi;

import os;
import std;
import wasi.pool;
import wasi.store_component;
import component.native;
import runtime.exec;
import runtime.budget;
import runtime.store;
import component.linker;
import component.resource;
import component.error;
import component.instance;
import component.canonical;
import component.sections;
import component.reader;
import component.semver;
import wasi.preview3;
import wasi.host_call;
import wasi.preview2;
import wasi.context;
import wasi.filesystem;
import wasi.sockets;

fn uses_preview3(c: const wcomp::Component&) -> bool {
    var p2 = false;
    var imported = false;
    var section: i64 = 0;
    while section < c.sections.len {
        let sec = c.sections[section];
        section = sec.next;
        if sec.id != 10 && sec.id != 11 { continue; }
        var i = sec.first;
        while i < sec.end {
            let item = c.items[i];
            i = item.next;
            let name = wcomp::comp_name(c, item.name);
            if sec.id == 11 && item.sort == 5 {
                if wcomp::wit_candidate(P3_RUN, name, "") { return true; }
                if wcomp::wit_candidate(P2_RUN, name, "") { p2 = true; }
            } else if sec.id == 10 && name.len >= 10 && name[..5] == "wasi:" {
                let at = wcomp::split_at(name, '@');
                if at+5 <= name.len && name[at..at+5] == "@0.3." { imported = true; }
            }
        }
    }
    return imported && !p2;
}

fn run_preview2(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:]) -> i32, bool, wcomp::ComponentError {
    var ctx = Preview2 { detect_terminals: true, .. };
    let code, linked, e = run_preview2_with_context(eng, s, raw, ctx);
    close_files(ctx);
    return code, linked, e;
}

fn run_preview2_with_context(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:], ctx: Preview2&, limits: wrt::ExecutionLimits = wrt::ExecutionLimits {}) -> i32, bool, wcomp::ComponentError {
    return run_component_command(eng,s,raw,ctx,limits,false,false);
}

fn run_component_command(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:], ctx: Preview2&, limits: wrt::ExecutionLimits,
    trusted: bool, spectre: bool, preview: i64 = 0) -> i32, bool, wcomp::ComponentError {
    s.wasi_clock_origin = clock_ns() as! u64;
    var c = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: host, .. };
    let prepared = prepare_command(eng,raw,limits,trusted,spectre,plan);
    if prepared.kind != wcomp::ComponentErrorKind.None { return 1,false,prepared; }
    return run_planned_command(eng,s,ctx,limits,plan,preview);
}

fn prepare_command(eng: wrt::Engine&, raw: const u8[:], limits: wrt::ExecutionLimits,
    trusted: bool, spectre: bool, plan: wcomp::ComponentPre&) -> wcomp::ComponentError {
    if trusted {
        var msg: u8[>..] = [];
        if !load_trusted_component(eng,raw,limits,spectre,plan,msg) {
            return wcomp::component_error(wcomp::ComponentErrorKind.Decode,msg);
        }
        return wcomp::ComponentError {};
    }
    let policy = wcomp::ComponentLimits {};
    return wcomp::compile_component(eng,raw,plan,policy);
}

fn run_planned_command(eng: wrt::Engine&, s: wrt::Store&, ctx: Preview2&, limits: wrt::ExecutionLimits,
    plan: wcomp::ComponentPre&, preview: i64) -> i32, bool, wcomp::ComponentError {
    var l = wcomp::ComponentLinker {};
    ctx.preview3 = if preview == 0 { uses_preview3(plan.component) } else { preview == 3 };
    let registered = if ctx.preview3 { add_preview3(l, ctx) } else { add_preview2(l, ctx) };
    if registered.kind != wcomp::ComponentErrorKind.None { return 1, false, registered; }
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    wrt::set_execution_limits(s,limits);
    ctx.epoch_deadline = s.epoch_deadline;
    ctx.epoch_expired = false;
    let status, linked, result = execute_component_command(eng,s,ctx,l,inst,plan) { event, params, out =>
        host_call(ctx,s,inst,event,params,out)
    };
    if plan.native_images.len != 0 { wcomp::release_native(inst); }
    let _ = return_slots(ctx.pool,ctx.held);
    ctx.held = SlotRequest {};
    ctx.bridge_owned = false;
    return status,linked,result;
}

fn prepare_component_command(eng: wrt::Engine&, ctx: Preview2&, l: wcomp::ComponentLinker&,
    plan: wcomp::ComponentPre&) -> wcomp::ComponentError {
    let linked = wcomp::prelink_component(eng,l,plan);
    if linked.kind != wcomp::ComponentErrorKind.None {
        close_sockets(ctx);
        return wcomp::component_error(linked.kind, linked.message);
    }
    if ctx.pool.limit > 0 {
        let needs = SlotRequest { stores: 1, instances: plan.core_instances, memories: plan.memories, tables: plan.tables };
        let rc = take_slots(ctx.pool,needs);
        if rc != 0 {
            close_sockets(ctx);
            if rc < 0 { return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,"failed to reserve pooling resources"); }
            return wcomp::component_error(wcomp::ComponentErrorKind.Runtime,
                str("maximum concurrent ",slot_name(rc)," limit of ",ctx.pool.limit," reached"));
        }
        ctx.held = needs;
    }
    return wcomp::ComponentError {};
}

fn select_run_interface(ctx: const Preview2&, inst: const wcomp::ComponentInstance&) -> const u8[:], wcomp::ComponentError {
    if !ctx.preview3 { return P2_RUN, wcomp::ComponentError {}; }
    let id, _ = wcomp::get_func(inst, "run", P3_RUN);
    if id >= 0 { return P3_RUN, wcomp::ComponentError {}; }
    let top, _ = wcomp::get_func(inst, "run");
    if top < 0 { return "", wcomp::link_error("component does not export 'wasi:cli/run@0.3.0::run'"); }
    return "", wcomp::ComponentError {};
}

fn finish_component_command(ctx: Preview2&, inst: const wcomp::ComponentInstance&,
    result: wcomp::ComponentVal, err: wcomp::ComponentError) -> i32, bool, wcomp::ComponentError {
    close_sockets(ctx);
    if ctx.exited { return ctx.code, true, wcomp::ComponentError {}; }
    if err.kind != wcomp::ComponentErrorKind.None { return 1, true, wcomp::component_error(err.kind, err.message); }
    if result.ty == 0 { return 0, true, wcomp::ComponentError {}; }
    if ctx.preview3 {
        if result.ty >= 128 && inst.bindings.types[result.ty-128].tag == 0x6a { return result.bits as i32, true, wcomp::ComponentError {}; }
        return 1, true, wcomp::canon_error("unexpected return value from wasi:cli/run@0.3.0::run");
    }
    if result.ty == ctx.unit_result { return result.bits as i32, true, wcomp::ComponentError {}; }
    return 1, true, wcomp::canon_error("unexpected return value from wasi:cli/run@0.2.0::run");
}

fn execute_component_command<H>(eng: wrt::Engine&, s: wrt::Store&, ctx: Preview2&, l: wcomp::ComponentLinker&,
    inst: wcomp::ComponentInstance&, plan: wcomp::ComponentPre&) -> i32, bool, wcomp::ComponentError {
    let prep = prepare_component_command(eng, ctx, l, plan);
    if prep.kind != wcomp::ComponentErrorKind.None { return 1, false, prep; }
    let linked = wcomp::instantiate_prepared(eng,s,plan,inst,H);
    if linked.kind != wcomp::ComponentErrorKind.None { close_sockets(ctx); return 1, false, wcomp::component_error(linked.kind, linked.message); }
    let interface, sel_err = select_run_interface(ctx, inst);
    if sel_err.kind != wcomp::ComponentErrorKind.None { return 1, true, sel_err; }
    let argv: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    let err = wcomp::call_interface(eng, s, inst, interface, "run", argv, result, H);
    return finish_component_command(ctx, inst, result, err);
}
