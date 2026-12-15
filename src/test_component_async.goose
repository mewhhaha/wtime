import std;
import os;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.resource;
import component.canonical;
import component.instance;
import component.channels;
import component.tasks;
import component.error;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn u32_value(n: u64) -> wcomp::ComponentVal {
    return wcomp::ComponentVal { ty: wcomp::U32, bits: n, .. };
}

// The first six guests come from component_async_03.rs. The synchronous
// double-inc lift comes from wasi_http_sockets_async.rs.
fn exercise(eng: wrt::Engine&, path: const u8[:], mode: i64) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing async fixture");
    var l = wcomp::ComponentLinker {};
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let none: i64[0] = [];
    let res = wcomp::fresh_resource_type_id();
    var own: i64 = 0;
    var dropped: i64 = 0;
    var yields: i64 = 0;
    if mode <= 1 {
        success(wcomp::linker_func(l, 0, "host-add", [wcomp::U32, wcomp::U32], wcomp::U32, 1, mode == 1));
    } else if mode == 7 {
        success(wcomp::linker_func(l, 0, "async-inc", [wcomp::U32], wcomp::U32, 7));
    } else if mode == 3 {
        success(wcomp::linker_resource(l, 0, "res", res, wcomp::ResourceDestructor { kind: wcomp::DestructorKind.Host, id: 5, .. }));
        own = wcomp::handle_type(l, res, true);
        success(wcomp::linker_func(l, 0, "make-res", none, own, 2));
        success(wcomp::linker_func(l, 0, "take-pair", [own, wcomp::CHAR], wcomp::U32, 3, true));
        success(wcomp::linker_func(l, 0, "bad-host", [wcomp::U32], wcomp::U32, 4, true));
    }
    fn host(event: wcomp::ComponentHostCall, params: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
        if event.id == 1 {
            if params[0].bits == 30 && event.poll >= 0 && event.poll < 2 { result.pending = true; yields += 1; }
            else { result = u32_value(params[0].bits+params[1].bits); }
        }
        else if event.id == 2 {
            let h, e = wcomp::new_own(table, res, 77);
            success(e);
            result = wcomp::ComponentVal { ty: own, bits: h as u64, .. };
        } else if event.id == 5 {
            check(event.destructor.rep == 77, "wrong resource");
            dropped += 1;
        } else if event.id == 7 {
            if event.poll == 0 {
                result.pending = true;
                result.bits = params[0].bits + 10;
                yields += 1;
            } else {
                check(event.poll == 1 && event.token == params[0].bits + 10, "missing scalar continuation");
                result = u32_value(event.token);
            }
        } else if event.id != 4 { check(false, "unexpected host call"); }
        return wcomp::ComponentError {};
    }
    let linked = wcomp::instantiate_component(eng, s, l, raw, inst) { event, params, out => host(event, params, out) };
    if mode == 0 {
        check(linked.kind == wcomp::ComponentErrorKind.Link && linked.message == "function import async type mismatch", "mismatched import accepted");
        return;
    }
    success(linked);
    let unit: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    fn invoke(name: const u8[:], inputs: const wcomp::ComponentVal[:]) -> wcomp::ComponentError {
        return wcomp::call_interface(eng, s, inst, "", name, inputs, result) { event, params, out => host(event, params, out) };
    }
    fn poll(name: const u8[:], arg: wcomp::ComponentVal) -> i64 {
        let deadline, err = wcomp::poll_interface(eng, s, inst, "", name, [arg], result) { event, params, out => host(event, params, out) };
        success(err);
        return deadline;
    }
    fn drained() {
        check(inst.live_handles == 0 && inst.buffered_items == 0 && inst.debug_bytes.len == 0 && inst.tasks.len == 0, "async resources leaked");
    }
    if mode == 7 {
        let _, typed = wcomp::get_typed_func(inst,"double-inc",[wcomp::U32],wcomp::U32);
        success(typed);
        for i in 3 {
            let wake, e = wcomp::poll_sync_interface(eng,s,inst,"","double-inc",[u32_value(22)],result) { event, params, out =>
                host(event,params,out)
            };
            success(e);
            check((wake >= 0) == (i < 2), "expected two independent host yields");
        }
        check(result.ty == wcomp::U32 && result.bits == 42 && yields == 2, "double-inc result");
        drained();
    } else if mode == 1 {
        success(invoke("run-async", [u32_value(20)]));
        check(result.ty == wcomp::U32 && result.bits == 69 && inst.backpressure > 0, "async builtin sum");
        drained();
        check(poll("run-async", u32_value(50)) < 0 && result.bits == 129, "async poll sum");
        drained();
        check(poll("run-async", u32_value(30)) >= 0, "missing first yield");
        check(poll("run-async", u32_value(30)) >= 0, "missing second yield");
        check(poll("run-async", u32_value(30)) < 0 && result.bits == 89 && yields == 2, "async callback resume");
        drained();
    } else if mode == 2 {
        success(invoke("run-cb", [u32_value(100)]));
        check(result.bits == 104, "callback result");
        drained();
        check(poll("run-cb", u32_value(200)) < 0 && result.bits == 204, "callback poll");
        drained();
    } else if mode == 3 {
        let e = invoke("call-bad-host", unit);
        check(e.message == "component result type mismatch", "bad host result");
        let bad = invoke("try-bad-char", unit);
        check(bad.message == "invalid Unicode scalar value" && dropped == 0, "own rollback");
        success(invoke("drop-saved", unit));
        check(result.bits == 1 && dropped == 1, "saved own destructor");
    } else if mode == 4 {
        inst.bytes.append("hi");
        let e = invoke("echo", [wcomp::ComponentVal { ty: wcomp::STRING, length: 2, .. }]);
        check(e.message == "cannot leave component instance" && inst.backpressure == 0, "realloc guard");
    } else if mode == 5 {
        success(invoke("make-raw", unit));
        check(result.bits != 0, "empty handle");
        let saved = result;
        let e = invoke("drop-raw", [saved]);
        check(e.kind == wcomp::ComponentErrorKind.Resource && inst.live_handles == 2, "nested handle isolation");
    } else {
        let id, e = wcomp::get_func(inst, "await-future");
        success(e);
        let sig = bindings.types[bindings.funcs[id].signature-128];
        let ty = bindings.fields[sig.first].ty;
        let index, made = wcomp::new_channel(inst, ty);
        success(made);
        let reader = wcomp::ComponentVal { ty: ty, bits: inst.channels[index].reader as u64, .. };
        check(poll("await-future", reader) >= 0, "guest did not park");
        check(poll("await-future", reader) >= 0, "premature resume");
        let status, sent = wcomp::resolve_future(inst, index, u32_value(9876));
        success(sent);
        check(status == 0, "blocked writer");
        wcomp::close_endpoint(inst, index, false);
        check(poll("await-future", reader) < 0 && result.bits == 9880, "pending future delivery");
        drained();
        let deadlock = invoke("deadlock-wait", unit);
        check(deadlock.message == "deadlock waiting on waitable-set", "deadlock");
        success(invoke("poll-empty", [u32_value(16)]));
        check(result.bits == 0, "empty event output");
        let bad = invoke("poll-empty", [u32_value(17)]);
        check(bad.kind == wcomp::ComponentErrorKind.CanonicalAbi, "unaligned poll");
    }
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let argv = args();
    exercise(eng, argv[1], 0);
    for i in 1..8 { exercise(eng, argv[i], i); }
}
