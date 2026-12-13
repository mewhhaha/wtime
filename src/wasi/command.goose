namespace wwasi;

import os;
import runtime.exec;
import runtime.budget;
import runtime.store;
import component.linker;
import component.resource;
import component.error;
import component.instance;
import component.canonical;
import wasi.preview2;
import wasi.context;
import wasi.filesystem;
import wasi.sockets;

fn run_preview2(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:]) -> i32, bool, wcomp::ComponentError {
    var ctx = Preview2 { detect_terminals: true, .. };
    let code, linked, e = run_preview2_with_context(eng, s, raw, ctx);
    close_files(ctx);
    return code, linked, e;
}

fn run_preview2_with_context(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:], ctx: Preview2&, limits: wrt::ExecutionLimits = wrt::ExecutionLimits {}) -> i32, bool, wcomp::ComponentError {
    s.wasi_clock_origin = clock_ns() as! u64;
    var l = wcomp::ComponentLinker {};
    let registered = add_preview2(l, ctx);
    if registered.kind != wcomp::ComponentErrorKind.None { return 1, false, registered; }
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    wrt::set_execution_limits(s,limits);
    ctx.epoch_deadline = s.epoch_deadline;
    ctx.epoch_expired = false;
    let linked = wcomp::instantiate_component(eng, s, l, raw, inst) { event, params, out =>
        preview2_call(ctx, s, inst, event, params, out)
    };
    if linked.kind != wcomp::ComponentErrorKind.None { close_sockets(ctx); return 1, false, wcomp::component_error(linked.kind, linked.message); }
    let argv: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    let err = wcomp::call_interface(eng, s, inst, P2_RUN, "run", argv, result) { event, params, out =>
        preview2_call(ctx, s, inst, event, params, out)
    };
    close_sockets(ctx);
    if ctx.exited { return ctx.code, true, wcomp::ComponentError {}; }
    if err.kind != wcomp::ComponentErrorKind.None { return 1, true, wcomp::component_error(err.kind, err.message); }
    if result.ty == 0 { return 0, true, wcomp::ComponentError {}; }
    if result.ty == ctx.unit_result { return result.bits as i32, true, wcomp::ComponentError {}; }
    return 1, true, wcomp::canon_error("unexpected return value from wasi:cli/run@0.2.0::run");
}
