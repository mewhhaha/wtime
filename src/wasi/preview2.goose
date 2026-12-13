namespace wwasi;

import std;
import os;
import component.linker;
import component.resource;
import component.canonical;
import component.indirect;
import component.instance;
import component.error;
import runtime.store;
import runtime.exec;

let P2_RUN = "wasi:cli/run@0.2.0";
let P2_STDOUT: u32 = 1;
let P2_STDERR: u32 = 2;
let P2_WRITE_FLUSH: u32 = 3;
let P2_EXIT: u32 = 4;
let P2_EXIT_CODE: u32 = 5;

struct Preview2 {
    output: u32 = 0,
    own_output: i64 = 0,
    write_result: i64 = 0,
    unit_result: i64 = 0,
    exited: bool = false,
    code: i32 = 0,
}

fn result_type(l: wcomp::ComponentLinker&, ok: i64, err: i64) -> i64 {
    let first = l.fields.len;
    l.fields.push(wcomp::TypeField { ty: ok, .. });
    l.fields.push(wcomp::TypeField { ty: err, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6a, first: first, end: l.fields.len, .. });
}

fn add_preview2(l: wcomp::ComponentLinker&, ctx: Preview2&) -> wcomp::ComponentError {
    let unit: i64[0] = [];
    let err_id = wcomp::fresh_resource_type_id();
    let errors = wcomp::linker_instance(l, 0, "wasi:io/error@0.2.0");
    let r = wcomp::linker_resource(l, errors, "error", err_id);
    if r.kind != wcomp::ComponentErrorKind.None { return r; }
    let own_err = wcomp::handle_type(l, err_id, true);
    let first = l.fields.len;
    let failed = wcomp::save_name(l, "last-operation-failed");
    let closed = wcomp::save_name(l, "closed");
    l.fields.push(wcomp::TypeField { name: failed, ty: own_err });
    l.fields.push(wcomp::TypeField { name: closed, ty: 0 });
    let stream_err = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x71, first: first, end: l.fields.len, .. });
    ctx.write_result = result_type(l, 0, stream_err);
    ctx.unit_result = result_type(l, 0, 0);
    l.fields.push(wcomp::TypeField { ty: wcomp::U8, .. });
    let bytes = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x70, first: l.fields.len-1, end: l.fields.len, .. });

    // stdout, stderr and streams expose the very same nominal resource.
    ctx.output = wcomp::fresh_resource_type_id();
    ctx.own_output = wcomp::handle_type(l, ctx.output, true);
    let borrowed = wcomp::handle_type(l, ctx.output, false);
    let streams = wcomp::linker_instance(l, 0, "wasi:io/streams@0.2.0");
    wcomp::bind_member(l, streams, "stream-error", 3, stream_err);
    for j in 3 {
        var group = streams;
        if j != 2 {
            group = wcomp::linker_instance(l, 0, if j == 0 { "wasi:cli/stdout@0.2.0" } else { "wasi:cli/stderr@0.2.0" });
            let declared = wcomp::linker_func(l, group, if j == 0 { "get-stdout" } else { "get-stderr" },
                unit, ctx.own_output, if j == 0 { P2_STDOUT } else { P2_STDERR });
            if declared.kind != wcomp::ComponentErrorKind.None { return declared; }
        }
        let resource = wcomp::linker_resource(l, group, "output-stream", ctx.output);
        if resource.kind != wcomp::ComponentErrorKind.None { return resource; }
    }
    let write_args: i64[2] = [borrowed, bytes];
    let write = wcomp::linker_func(l, streams, "[method]output-stream.blocking-write-and-flush", write_args, ctx.write_result, P2_WRITE_FLUSH);
    if write.kind != wcomp::ComponentErrorKind.None { return write; }
    let exits = wcomp::linker_instance(l, 0, "wasi:cli/exit@0.2.0");
    let status: i64[1] = [ctx.unit_result];
    let e = wcomp::linker_func(l, exits, "exit", status, 0, P2_EXIT);
    if e.kind != wcomp::ComponentErrorKind.None { return e; }
    let code: i64[1] = [wcomp::U8];
    return wcomp::linker_func(l, exits, "exit-with-code", code, 0, P2_EXIT_CODE);
}

fn preview2_call(ctx: Preview2&, inst: wcomp::ComponentInstance&, event: wcomp::ComponentHostCall,
    args: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
    if event.destructor.callback.kind == wcomp::DestructorKind.Payload { return wcomp::ComponentError {}; }
    if event.id == P2_STDOUT || event.id == P2_STDERR {
        let handle, made = wcomp::new_host_own(inst.resources, ctx.output, ctx.output, event.id as u64);
        if made.kind != wcomp::ComponentErrorKind.None { return made; }
        result.ty = ctx.own_output;
        result.bits = handle.table_id as u64;
    } else if event.id == P2_WRITE_FLUSH {
        let stream, found = wcomp::get_payload(inst.resources, ctx.output, args[0].bits as u32, ctx.output);
        if found.kind != wcomp::ComponentErrorKind.None { return found; }
        let bytes = wcomp::byte_contents(inst, args[1]);
        if stream == P2_STDOUT { write_stdout(bytes); }
        else if stream == P2_STDERR { write_stderr(bytes); }
        else { return wcomp::resource_error("unknown output stream"); }
        result.ty = ctx.write_result;
        result.bits = 0;
    } else if event.id == P2_EXIT || event.id == P2_EXIT_CODE {
        ctx.exited = true;
        ctx.code = args[0].bits as i32;
        // An exit import unwinds the guest immediately, even for status 0.
        return wcomp::component_error(wcomp::ComponentErrorKind.Runtime, "WASI exit");
    } else { return wcomp::link_error("unsupported Preview 2 import"); }
    return wcomp::ComponentError {};
}

fn run_preview2(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:]) -> i32, bool, wcomp::ComponentError {
    var ctx = Preview2 {};
    var l = wcomp::ComponentLinker {};
    let registered = add_preview2(l, ctx);
    if registered.kind != wcomp::ComponentErrorKind.None { return 1, false, registered; }
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let linked = wcomp::instantiate_component(eng, s, l, raw, inst) { event, params, out =>
        preview2_call(ctx, inst, event, params, out)
    };
    if linked.kind != wcomp::ComponentErrorKind.None { return 1, false, wcomp::component_error(linked.kind, linked.message); }
    let argv: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    let err = wcomp::call_interface(eng, s, inst, P2_RUN, "run", argv, result) { event, params, out =>
        preview2_call(ctx, inst, event, params, out)
    };
    if ctx.exited { return ctx.code, true, wcomp::ComponentError {}; }
    if err.kind != wcomp::ComponentErrorKind.None { return 1, true, wcomp::component_error(err.kind, err.message); }
    if result.ty == 0 { return 0, true, wcomp::ComponentError {}; }
    if result.ty == ctx.unit_result { return result.bits as i32, true, wcomp::ComponentError {}; }
    return 1, true, wcomp::canon_error("unexpected return value from wasi:cli/run@0.2.0::run");
}
