// Port of async_component_runtime_interleaves_four_concurrent_wasi_p2_components_single_thread.
import component.linker;
import std;
import os;
import dictionary;
import types.features;
import decode.module;
import runtime.store;
import component.binary;
import component.resource;
import component.canonical;
import component.instance;
import component.error;
import component.tasks;
import wasi.context;
import wasi.preview2;
import wasi.sockets;

fn success(err: wcomp::ComponentError) {
    if err.kind != wcomp::ComponentErrorKind.None { print(err.kind," ",err.message); exit(1); }
}

fn main() {
    var raw: u8[>..] = [];
    let argv = args();
    assert(read_file(argv[1],raw));
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var component = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component, host: host, .. };
    var linker = wcomp::ComponentLinker {};
    var types = wwasi::Preview2 {};
    success(wwasi::add_preview2(linker,types));
    success(wcomp::compile_component(eng,raw,plan));
    success(wcomp::prelink_component(eng,linker,plan));

    fn setup(s: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&) {
        wrt::store_init(s,eng);
        wwasi::copy_preview2_types(types,ctx);
        let err = wcomp::instantiate_prepared(eng,s,plan,inst) { event, params, out =>
            wwasi::preview2_call(ctx,s,inst,event,params,out)
        };
        success(err);
    }

    fn poll(s: wrt::Store&, inst: wcomp::ComponentInstance&, ctx: wwasi::Preview2&, val: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
        let empty: wcomp::ComponentVal[0] = [];
        let wake, err = wcomp::poll_sync_interface(eng,s,inst,"wasi:cli/run@0.2.0","run",empty,val) { event, params, out =>
            wwasi::preview2_call(ctx,s,inst,event,params,out)
        };
        return wake,err;
    }

    fn verify(ctx: wwasi::Preview2&, table: wcomp::ResourceTable&, result: wcomp::ComponentVal) {
        assert(result.ty == ctx.unit_result && result.bits == 0);
        assert(table.handles.count == 0 && ctx.messages.count == 0 && ctx.inflight_http == 0);
        print(ctx.stdout);
        wwasi::close_sockets(ctx);
    }

    var s0 = wrt::Store {};
    var l0 = wcomp::ComponentLinker {};
    var t0 = wcomp::ResourceTable {};
    var i0 = wcomp::ComponentInstance { bindings: l0, resources: t0, .. };
    var c0 = wwasi::Preview2 { stdout_mode: 0, allow_loopback: true, .. };
    setup(s0,i0,c0);
    var s1 = wrt::Store {};
    var l1 = wcomp::ComponentLinker {};
    var t1 = wcomp::ResourceTable {};
    var i1 = wcomp::ComponentInstance { bindings: l1, resources: t1, .. };
    var c1 = wwasi::Preview2 { stdout_mode: 0, allow_loopback: true, .. };
    setup(s1,i1,c1);
    var s2 = wrt::Store {};
    var l2 = wcomp::ComponentLinker {};
    var t2 = wcomp::ResourceTable {};
    var i2 = wcomp::ComponentInstance { bindings: l2, resources: t2, .. };
    var c2 = wwasi::Preview2 { stdout_mode: 0, allow_loopback: true, .. };
    setup(s2,i2,c2);
    var s3 = wrt::Store {};
    var l3 = wcomp::ComponentLinker {};
    var t3 = wcomp::ResourceTable {};
    var i3 = wcomp::ComponentInstance { bindings: l3, resources: t3, .. };
    var c3 = wwasi::Preview2 { stdout_mode: 0, allow_loopback: true, .. };
    setup(s3,i3,c3);

    var results: wcomp::ComponentVal[4] = [wcomp::ComponentVal {}; 4];
    var errors: wcomp::ComponentError[4] = [wcomp::ComponentError {}; 4];
    fn step(i: i64, val: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
        if i == 0 { return poll(s0,i0,c0,val); }
        if i == 1 { return poll(s1,i1,c1,val); }
        if i == 2 { return poll(s2,i2,c2,val); }
        return poll(s3,i3,c3,val);
    }
    let start = clock_ns();
    wcomp::run_concurrent(4,results,errors) { i, val => step(i,val) };
    print((clock_ns()-start)/1000000);
    for err in errors { success(err); }
    verify(c0,t0,results[0]);
    verify(c1,t1,results[1]);
    verify(c2,t2,results[2]);
    verify(c3,t3,results[3]);

    // Cancel a second invocation while its first clock poll is parked.
    // The guest's own timer handle stays with its instance on a trap,
    // but the in-flight host call must release its arguments and borrows.
    var pending = wcomp::ComponentVal {};
    let wake, started = poll(s0,i0,c0,pending);
    success(started);
    assert(wake >= 0 && i0.parked && i0.lower.adapter >= 0);
    wrt::store_cancel(s0);
    let end, cancelled = poll(s0,i0,c0,pending);
    assert(end < 0 && cancelled.message == "execution cancelled");
    assert(!i0.parked && i0.lower.adapter < 0 && i0.sync_lift < 0);
    assert(i0.transfers.len == 0 && i0.arguments.len == 0 && i0.call_depth == 0);
    assert(s0.frames.len == 0 && s0.locals.len == 0 && s0.labels.len == 0 && s0.stack.len == 0);
}
