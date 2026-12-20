// Resolve the runtime before the native machine and component graph to bound goosew stack use.
import runtime.exec;
import runtime.store;
import wasi.store_machine;
import std;
import os;
import types.features;
import decode.module;
import component.linker;
import component.resource;
import component.canonical;
import component.instance;
import component.channels;
import component.channel_host;
import component.tasks;
import component.error;
import component.native;
import component.binary;
import wasi.store_component;
import types.types;
import types.error;
import component.validation_canon;
import component.waitables;
import component.objects;
import runtime.host;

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
fn exercise(eng: wrt::Engine&, path: const u8[:], mode: i64, native: bool = false, metered: bool = false) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    if metered {
        check(wrt::fuel_async_yield_interval(s).msg == "fuel consumption is not configured on this Store","unmetered interval");
        s.budget.has_fuel = true;
        s.budget.fuel = 100000;
        let zero: u64 = 0;
        check(wrt::fuel_async_yield_interval(s,&zero).msg == "fuel_async_yield_interval must be greater than zero","zero interval");
    }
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
    var cancellations: i64 = 0;
    if mode == 14 {
        success(wcomp::linker_func(l, 0, "sum5", [wcomp::U32; 5], wcomp::U32, 14, true));
    } else if mode == 15 {
        success(wcomp::linker_func(l, 0, "ping", none, 0, 15));
    } else if mode == 17 {
        success(wcomp::linker_func(l, 0, "host-get", none, wcomp::U32, 4, true));
    } else if mode == 0 {
        success(wcomp::linker_func(l, 0, "host-add", [wcomp::U32, wcomp::U32], wcomp::U32, 1, false, ["a", "b"]));
    } else if mode == 1 || mode >= 18 {
        success(wcomp::linker_func(l, 0, "host-add", [wcomp::U32, wcomp::U32], wcomp::U32, 1, true));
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
        } else if event.id == 14 {
            check(params.len == 5, "async spill width");
            var sum: u64 = 0;
            for x in params { sum += x.bits; }
            result = u32_value(sum);
        } else if event.id == 7 {
            if event.poll == 0 {
                result.pending = true;
                result.bits = params[0].bits + 10;
                yields += 1;
            } else {
                check(event.poll == 1 && event.token == params[0].bits + 10, "missing scalar continuation");
                if s.cancelled { cancellations += 1; }
                result = u32_value(event.token);
            }
        } else if event.id != 4 { check(false, "unexpected host call"); }
        return wcomp::ComponentError {};
    }
    var linked = wcomp::ComponentError {};
    var c = wcomp::Component {};
    var imports = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: imports, .. };
    if native {
        var msg: u8[>..] = [];
        check(wwasi::load_trusted_component(eng,raw,s.budget,false,plan,msg),msg);
        linked = wcomp::prelink_component(eng,l,plan);
    } else {
        linked = wcomp::prepare_component(eng,l,raw,plan);
    }
    if linked.kind == wcomp::ComponentErrorKind.None {
        linked = wcomp::instantiate_prepared(eng,s,plan,inst) { event, params, out => host(event,params,out) };
        check((inst.native_modules.len > 0) == native,"unexpected execution mode");
    }
    if mode == 15 {
        check(linked.kind == wcomp::ComponentErrorKind.Link && linked.message == "function import 'ping' type mismatch: host provides ComponentFuncType { params: [], result: None, is_async: false }, component expects ComponentFuncType { params: [], result: None, is_async: true }", linked.message);
        return;
    }
    if mode == 0 {
        check(linked.kind == wcomp::ComponentErrorKind.Link && linked.message == "function import 'host-add' type mismatch: host provides ComponentFuncType { params: [(\"a\", U32), (\"b\", U32)], result: Some(U32), is_async: false }, component expects ComponentFuncType { params: [(\"a\", U32), (\"b\", U32)], result: Some(U32), is_async: true }", linked.message);
        return;
    }
    success(linked);
    let unit: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    fn invoke(name: const u8[:], inputs: const wcomp::ComponentVal[:]) -> wcomp::ComponentError {
        return wcomp::call_interface(eng, s, inst, "", name, inputs, result) { event, params, out => host(event, params, out) };
    }
    fn poll_call(name: const u8[:], inputs: const wcomp::ComponentVal[:]) -> i64, wcomp::ComponentError {
        return wcomp::poll_interface(eng, s, inst, "", name, inputs, result) { event, params, out => host(event, params, out) };
    }
    fn poll(name: const u8[:], arg: wcomp::ComponentVal) -> i64 {
        let deadline, err = poll_call(name,[arg]);
        success(err);
        return deadline;
    }
    fn diagnostic(err: wcomp::ComponentError, expected: const u8[:]) -> bool {
        if !native { return err.message == expected; }
        return wcomp::component_display_text(err.message) == expected &&
            find(err.message,"\nwasm backtrace:\n    0: module[") >= 0;
    }
    fn import_error(err: wcomp::ComponentError, message: const u8[:]) {
        let expected = if native { wcomp::ComponentErrorKind.CanonicalAbi } else { wcomp::ComponentErrorKind.Runtime };
        if err.kind != expected || !diagnostic(err,message) {
            print("expected ", expected, " ", message, ", got ", err.kind, " ", err.message);
            exit(1);
        }
    }
    fn drained() {
        check(inst.live_handles == 0 && inst.buffered_items == 0 && inst.debug_bytes.len == 0 && inst.tasks.len == 0, "async resources leaked");
    }
    if metered {
        let interval: u64 = 1;
        var baseline: u64 = 0;
        // Compare an unsliced call, cancellation at a fuel yield,
        // a complete sliced call and a final call with slicing disabled.
        for pass in 4 {
            if pass == 1 { check(wrt::fuel_async_yield_interval(s,&interval).kind == wtype::ErrorKind.None,"enable slicing"); }
            if pass == 3 { check(wrt::fuel_async_yield_interval(s).kind == wtype::ErrorKind.None,"disable slicing"); }
            var sliced: i64 = 0;
            let before = s.budget.fuel;
            let prior = yields;
            for attempt in 100 {
                let wake, e = if mode == 7 {
                    wcomp::poll_sync_interface(eng,s,inst,"","double-inc",[u32_value(22)],result,host)
                } else { poll_call("run-async",[u32_value(20)]) };
                if s.cancelled {
                    check(wake < 0 && e.message == "execution cancelled","fuel cancellation");
                    wrt::store_reset_cancellation(s);
                    break;
                }
                success(e);
                if wake < 0 { break; }
                check(attempt < 99 && inst.parked,"unbounded async poll");
                if inst.native_poll.pending_debit != 0 {
                    check(wake == 0 && inst.native_poll.waiting,"fuel yield must schedule another poll");
                    sliced += 1;
                    if pass == 1 { wrt::store_cancel(s); }
                }
            }
            check(!inst.native_poll.waiting && !inst.parked && inst.native_depth == 0 && s.stack.len == 0,"fuel poll cleanup");
            check((sliced != 0) == (pass == 1 || pass == 2),"unexpected fuel yield count");
            if pass == 1 { continue; }
            if pass == 0 { baseline = before-s.budget.fuel; }
            check(baseline != 0 && before-s.budget.fuel == baseline,"changed fuel debit");
            check(result.bits == (if mode == 7 { 42 } else { 69 }),"metered result");
            if mode == 7 { check(yields-prior == 2,"host callback replayed"); }
        }
        drained();
    } else if mode == 7 {
        let _, typed = wcomp::get_typed_func(inst,"double-inc",[wcomp::U32],wcomp::U32);
        success(typed);
        // Cancel with a live scalar result slot, then reuse the same
        // instance. The cancellation token must be delivered exactly once.
        for i in 5 {
            if i == 1 { wrt::store_cancel(s); }
            let wake, e = wcomp::poll_sync_interface(eng,s,inst,"","double-inc",[u32_value(22)],result) { event, params, out =>
                host(event,params,out)
            };
            if i == 1 {
                check(wake < 0 && e.message == "execution cancelled" && cancellations == 1,"scalar cancellation");
                check(!inst.parked && !inst.native_poll.waiting && inst.native_depth == 0 &&
                    s.stack.len == 0 && inst.arguments.len == 0 && inst.transfers.len == 0,"retained scalar call");
                wrt::store_reset_cancellation(s);
                continue;
            }
            success(e);
            check((wake >= 0) == (i < 4), "expected two independent host yields");
        }
        check(result.ty == wcomp::U32 && result.bits == 42 && yields == 3 && cancellations == 1, "double-inc result");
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
        let missing = if native { "non-void component function returned no value" }
            else { "non-void async lowered component function returned no value" };
        check(diagnostic(e,missing), "bad host result");
        let bad = invoke("try-bad-char", unit);
        check(diagnostic(bad,"invalid Unicode scalar value") && dropped == 0, "own rollback");
        success(invoke("drop-saved", unit));
        check(result.bits == 1 && dropped == 1, "saved own destructor");
    } else if mode == 4 {
        inst.bytes.append("hi");
        let e = invoke("echo", [wcomp::ComponentVal { ty: wcomp::STRING, length: 2, .. }]);
        check(diagnostic(e,"cannot leave component instance") && inst.backpressure == 0, "realloc guard");
    } else if mode == 5 {
        success(invoke("make-raw", unit));
        check(result.bits != 0, "empty handle");
        let saved = result;
        let e = invoke("drop-raw", [saved]);
        let resource = if native { wcomp::ComponentErrorKind.Resource } else { wcomp::ComponentErrorKind.Runtime };
        check(e.kind == resource && inst.live_handles == 2, "nested handle isolation");
    } else if mode == 13 {
        success(invoke("run", [u32_value(35)]));
        check(result.bits == 42 && inst.backpressure == 1, "context and backpressure");
        let err = invoke("underflow", unit);
        import_error(err,"backpressure counter underflow");
    } else if mode == 14 {
        success(invoke("run", unit));
        check(result.ty == wcomp::U32 && result.bits == 150, "spilled sum");
    } else if mode == 16 {
        success(invoke("run-cb", unit));
        check(result.bits == 781, "callback result on delayed delivery");
        drained();
        let err = invoke("bad-read", unit);
        import_error(err,"unaligned Canonical ABI pointer 0x1 (required alignment 4)");
    } else if mode == 17 {
        let err = invoke("run", unit);
        import_error(err, if native { "non-void component function returned no value" }
            else { "non-void async lowered component function returned no value" });
    } else if mode == 24 {
        let err = invoke("run-async", [u32_value(20)]);
        import_error(err, "invalid Unicode scalar value 0xffffffff for char");
        check(inst.buffered_items == 0 && inst.channel_bytes.len == 0, "partial char write");
    } else if mode >= 18 {
        // Original u32 stream, unit, bool, char, f32 and f64. The guest
        // adds both words in the receive buffer to the other results.
        let sums: u64[6] = [69, 62, 63, 69, 62+0x7fc00000, 62+0x7ff80000];
        success(invoke("run-async", [u32_value(20)]));
        check(result.ty == wcomp::U32 && result.bits == sums[mode-18] && inst.backpressure > 0, "async builtin sum");
        drained();
    } else if mode >= 11 {
        let id, e = wcomp::get_func(inst, "run-cb");
        success(e);
        let sig = bindings.types[bindings.funcs[id].signature-128];
        let ty = bindings.fields[sig.first].ty;
        for delay in [0,2] {
            let index, made = wcomp::new_channel(inst, ty);
            success(made);
            let reader = wcomp::ComponentVal { ty: ty, bits: inst.channels[index].reader as u64, .. };
            for i in delay+1 {
                check(poll("run-cb", reader) >= 0, "callback did not park");
                check(inst.tasks.len == 1 && s.stack.len == 0 && s.frames.len == 0 && !inst.native_poll.waiting, "callback retained guest stack");
                let expected: u32 = if i == 0 && mode == 12 { 1 } else { 2 };
                check((inst.tasks[0].callback_status & 15) == expected, "wrong callback suspension point");
            }
            let status, sent = wcomp::resolve_future(inst, index, u32_value(9876));
            success(sent);
            check(status == 0, "callback write");
            wcomp::close_endpoint(inst, index, false);
            check(poll("run-cb", reader) < 0 && result.bits == 9880, "callback did not commit pending read");
            drained();
        }
    } else if mode >= 8 {
        for name in ["missing-void","missing","double-ret","ok-void"] {
            if mode == 8 && (name == "missing" || name == "ok-void") { continue; }
            if mode > 8 && name == "missing-void" { continue; }
            for attempt in 2 {
                var e = wcomp::ComponentError {};
                if attempt == 0 { e = invoke(name,unit); }
                else {
                    let wake,failed = poll_call(name,unit);
                    check(wake < 0,"failed task parked");
                    e = failed;
                }
                if name == "ok-void" && mode == 9 { success(e); }
                else if name == "double-ret" {
                    let msg = if mode == 10 { "canon task.cancel called after task already returned or cancelled" }
                        else { "canon task.return called more than once for the active async task" };
                    let kind = if native { wcomp::ComponentErrorKind.CanonicalAbi } else { wcomp::ComponentErrorKind.Runtime };
                    check(e.kind == kind && diagnostic(e,msg), "duplicate task resolution");
                } else {
                    check(e.kind == wcomp::ComponentErrorKind.CanonicalAbi, "task return error");
                    let msg = if name == "ok-void" { "async lifted task was cancelled via task.cancel" }
                        else { "async lifted function exited without calling task.return or task.cancel" };
                    check(e.message == msg, "task completion error");
                }
                drained();
            }
        }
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
        check(diagnostic(deadlock,"deadlock waiting on waitable-set"), "deadlock");
        success(invoke("poll-empty", [u32_value(16)]));
        check(result.bits == 0, "empty event output");
        let bad = invoke("poll-empty", [u32_value(17)]);
        let expected = if native { wcomp::ComponentErrorKind.CanonicalAbi } else { wcomp::ComponentErrorKind.Runtime };
        check(bad.kind == expected && diagnostic(bad, "unaligned Canonical ABI pointer 0x11 (required alignment 4)"), "unaligned poll");
    }
    if native {
        check(!inst.native_poll.waiting && inst.native_depth == 0,"retained native call");
        wcomp::release_native(inst);
    }
}

// Port the bounded stream and future transitions in component_async.rs
// and async_abi.rs through the host byte API and the canonical builtins.
fn channel_tests(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let mem, em = wrt::store_create_memory(s, wtype::MemoryType { limits: wtype::Limits { min: 1, has_max: true, max: 1 }, .. });
    check(wtype::err_is_ok(em) && mem.addr == 0, "guest memory");
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    l.fields.push(wcomp::TypeField { ty: wcomp::U8, .. });
    let stream = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x66, end: 1, .. });
    l.fields.push(wcomp::TypeField { ty: wcomp::U32, .. });
    let future = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x65, first: 1, end: 2, .. });
    let set, created = wcomp::new_object(inst, 0, true, "");
    success(created);
    fn unexpected(ev: wcomp::ComponentHostCall, args: const wcomp::ComponentVal[:], out: wcomp::ComponentVal&) -> wcomp::ComponentError {
        return wcomp::canon_error("unexpected host call");
    }
    fn push(i: i64, data: const u8[:], expected: u32) {
        let code, e = wcomp::push_bytes(inst, i, data) { ev, args, out => unexpected(ev, args, out) };
        success(e);
        check(code == expected, "write result");
    }
    fn pull(i: i64, count: i64, text: const u8[:]) {
        var data: u8[>..] = [];
        let code, e = wcomp::pull_bytes(inst, i, count, data) { ev, args, out => unexpected(ev, args, out) };
        success(e);
        check(code == (text.len as u32)<<4 && data == text, "stream contents");
    }
    l.fields.push(wcomp::TypeField { ty: 0, .. });
    let unit = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x65, first: 2, end: 3, .. });
    let units = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x66, first: 2, end: 3, .. });
    fn guest_call(op: u8, handle: u32, ptr: u32, n: u32, empty: bool = false) -> wcomp::ComponentError {
        s.stack.push(wtype::val_u32(handle));
        if op == 15 || op == 16 || op == 22 || op == 23 { s.stack.push(wtype::val_u32(ptr)); }
        if op == 15 || op == 16 { s.stack.push(wtype::val_u32(n)); }
        let ty = if op < 21 { (if empty { units } else { stream }) } else { (if empty { unit } else { future }) };
        let a = wcomp::Adapter { inputs: s.stack.len, op: op, address: 0, target: ty,
            options: wcomp::CanonOptions { memory: if empty { -1 } else { 0 }, .. }, .. };
        return wcomp::async_builtin(eng, s, inst, a) { ev, args, out => unexpected(ev, args, out) };
    }
    fn guest(op: u8, handle: u32, ptr: u32, n: u32, expected: u32) {
        success(guest_call(op, handle, ptr, n));
        if op == 13 { check(s.stack.len == 0, "subtask.drop result"); }
        else { check(s.stack.len == 1 && s.stack.pop().lo == expected, "canonical status"); }
    }
    fn event(code: u32, handle: u32, payload: u32) {
        let ev, e = wcomp::next_event(s, inst, set, false);
        success(e);
        check(ev.code == code && ev.handle == handle && ev.payload == payload, "waitable event");
    }
    fn drop_pair(i: i64) {
        wcomp::close_endpoint(inst, i, true);
        wcomp::close_endpoint(inst, i, false);
    }

    let a, ea = wcomp::new_bounded_stream(inst, stream, 3, 0);
    success(ea);
    let b, eb = wcomp::new_bounded_stream(inst, stream, 6, 0);
    success(eb);
    let aw = inst.channels[a].writer;
    let br = inst.channels[b].reader;
    let bw = inst.channels[b].writer;
    success(wcomp::join_waitable(inst, 0, aw, set));
    push(a, [1,2,3,4,5], 48);
    push(b, "abcd", 64);
    push(a, [4], wcomp::CHANNEL_BLOCKED);
    var vals: wcomp::ComponentVal[>..] = [];
    let nr, got = wcomp::pull_items(inst, b, 2, vals);
    success(got);
    check(nr == 32 && vals.len == 2 && vals[0].ty == wcomp::U8 && vals[0].bits == 97 &&
        vals[1].ty == wcomp::U8 && vals[1].bits == 98, "typed read from byte write");
    push(b, "efghij", 64);
    push(b, "kl", wcomp::CHANNEL_BLOCKED);
    check(inst.buffered_items == 12, "staged writes charged");
    guest(18, bw, 0, 0, 2);
    check(inst.buffered_items == 10, "cancel staged bytes");
    event(0, 0, 0);
    pull(a, 2, [1,2]);
    event(3, aw, 16);
    pull(a, 4, [3,4]);
    pull(b, 16, "cdefgh");
    check(inst.buffered_items == 0, "full drain");

    success(wcomp::join_waitable(inst, 0, br, set));
    let invalid_read = guest_call(15, br, 65535, 2);
    check(invalid_read.kind == wcomp::ComponentErrorKind.CanonicalAbi && s.stack.len == 0, "blocked read range");
    let over_count = guest_call(15, br, 0, 1000001);
    check(over_count.kind == wcomp::ComponentErrorKind.LimitExceeded && s.stack.len == 0, "stream count");
    guest(15, br, 8, 4, wcomp::CHANNEL_BLOCKED);
    guest(17, br, 0, 0, 2);
    guest(15, br, 16, 4, wcomp::CHANNEL_BLOCKED);
    push(b, "xyz", 48);
    push(b, "pq", 32);
    event(2, br, 48);
    let data, _ = wrt::mem_load_u32(s, 0, 16);
    check(data == 0x7a7978 && wrt::mem_read_u8(s, 0, 8) == 0, "blocked read commit");
    pull(b, 2, "pq");
    // Delivery raced cancellation. The first buffer must be written once
    // and the queued event must not commit into a subsequent read.
    guest(15, br, 24, 4, wcomp::CHANNEL_BLOCKED);
    push(b, "K", 16);
    guest(17, br, 0, 0, 16);
    check(wrt::mem_read_u8(s, 0, 24) == 75, "cancel lost committed read");
    wrt::mem_write_u8(s, 0, 24, 0);
    guest(15, br, 28, 4, wcomp::CHANNEL_BLOCKED);
    push(b, "LM", 32);
    event(2, br, 16);
    check(wrt::mem_read_u8(s, 0, 24) == 0 && wrt::mem_read_u8(s, 0, 28) == 0, "stale delivery");
    event(2, br, 32);
    check(wrt::mem_read_u8(s, 0, 28) == 76 && wrt::mem_read_u8(s, 0, 29) == 77, "second delivery");

    // Guest writes snapshot one item on blocking. Changing the source
    // after returning BLOCKED must not alter the accepted byte.
    push(a, "123", 48);
    let invalid_write = guest_call(16, aw, 65535, 2);
    check(invalid_write.kind == wcomp::ComponentErrorKind.CanonicalAbi && s.stack.len == 0 && inst.buffered_items == 3,
        "blocked write must validate the entire buffer before staging");
    guest(16, aw, 16, 3, wcomp::CHANNEL_BLOCKED);
    wrt::mem_write_u8(s, 0, 16, 0);
    pull(a, 1, "1");
    event(3, aw, 16);
    pull(a, 4, "23x");
    push(a, "123", 48);
    push(a, "ab", wcomp::CHANNEL_BLOCKED);
    wcomp::close_endpoint(inst, a, true);
    event(3, aw, 1);
    wcomp::close_endpoint(inst, a, false);

    inst.limits.max_list_elements = 4;
    let f, ef = wcomp::new_reserved_future(inst, future, 0);
    success(ef);
    push(b, "123", 48);
    let value = wcomp::ComponentVal { ty: wcomp::U32, bits: 99, .. };
    let code, e = wcomp::resolve_future(inst, f, value);
    success(e);
    check(code == 0 && inst.buffered_items == 4, "reserved completion");
    pull(b, 3, "123");
    let g, eg = wcomp::new_reserved_future(inst, future, 0);
    success(eg);
    wcomp::close_endpoint(inst, g, false);
    check(inst.buffered_items == 1, "unused reservation");
    wcomp::close_endpoint(inst, g, true);
    let result, taken = wcomp::take_future(inst, f);
    success(taken);
    check(result.bits == 99, "reserved future value");
    drop_pair(f);
    drop_pair(b);

    let h, eh = wcomp::new_channel(inst, future, 0);
    success(eh);
    let hw = inst.channels[h].writer;
    let hr = inst.channels[h].reader;
    success(wcomp::join_waitable(inst, 0, hw, set));
    let blocked, ew = wcomp::resolve_future(inst, h, value, true);
    success(ew);
    check(blocked == wcomp::CHANNEL_BLOCKED, "rendezvous pending");
    guest(25, hw, 0, 0, 2);
    check(inst.buffered_items == 0, "rendezvous cancellation");
    guest(22, hr, 32, 0, wcomp::CHANNEL_BLOCKED);
    guest(24, hr, 0, 0, 2);
    let again, retry = wcomp::resolve_future(inst, h, value, true);
    success(retry);
    check(again == wcomp::CHANNEL_BLOCKED, "cancelled reader");
    guest(22, hr, 36, 0, 0);
    event(5, hw, 0);
    let delivered, _ = wrt::mem_load_u32(s, 0, 36);
    check(delivered == 99 && wrt::mem_read_u8(s, 0, 32) == 0, "future delivery");
    drop_pair(h);
    let no_peer, ep = wcomp::new_channel(inst, future, 0);
    success(ep);
    wcomp::close_endpoint(inst, no_peer, true);
    let bad = guest_call(23, inst.channels[no_peer].writer, 65535, 0);
    check(bad.kind == wcomp::ComponentErrorKind.CanonicalAbi && s.stack.len == 0 &&
        bad.message == "unaligned Canonical ABI pointer 0xffff (required alignment 4)", "dropped future range");
    guest(23, inst.channels[no_peer].writer, 65532, 0, 1);
    wcomp::close_endpoint(inst, no_peer, false);

    // A unit future can block without any memory canonical option.
    let u, eu = wcomp::new_channel(inst, unit, 0);
    success(eu);
    let ur = inst.channels[u].reader;
    success(wcomp::join_waitable(inst, 0, ur, set));
    success(guest_call(22, ur, 0, 0, true));
    check(s.stack.pop().lo == wcomp::CHANNEL_BLOCKED, "unit future blocked");
    success(guest_call(23, inst.channels[u].writer, 0, 0, true));
    check(s.stack.pop().lo == 0, "unit future resolved");
    event(4, ur, 0);
    check(inst.buffered_items == 0, "unit future delivery");
    drop_pair(u);

    // Pending and immediate reads count units without accessing memory.
    let us, eus = wcomp::new_channel(inst, units, 0);
    success(eus);
    let us_reader = inst.channels[us].reader;
    success(wcomp::join_waitable(inst, 0, us_reader, set));
    success(guest_call(15, us_reader, 0xffffffff, 2, true));
    check(s.stack.pop().lo == wcomp::CHANNEL_BLOCKED, "unit stream blocked");
    success(guest_call(16, inst.channels[us].writer, 0xffffffff, 3, true));
    check(s.stack.pop().lo == 48 && inst.buffered_items == 3, "unit stream write");
    event(2, us_reader, 32);
    check(inst.buffered_items == 1, "unit read event count");
    success(guest_call(15, us_reader, 0xffffffff, 2, true));
    check(s.stack.pop().lo == 16 && inst.buffered_items == 0, "unit suffix");
    drop_pair(us);

    // Events are ordered across child and stream handles. A child
    // remains live until explicitly dropped, even after cancellation.
    let task, made = wcomp::new_subtask(inst, 0);
    success(made);
    check(wcomp::drop_subtask(inst, 0, task).kind == wcomp::ComponentErrorKind.Resource, "unresolved child dropped");
    check(wcomp::start_subtask(inst, 1, task).kind == wcomp::ComponentErrorKind.Resource, "foreign child");
    success(wcomp::join_waitable(inst, 0, task, set));
    success(wcomp::start_subtask(inst, 0, task));
    let state, es = wcomp::subtask_state(inst, 0, task);
    success(es);
    check(state == 1, "child start");
    let z, ez = wcomp::new_bounded_stream(inst, stream, 0, 0);
    success(ez);
    let zw = inst.channels[z].writer;
    success(wcomp::join_waitable(inst, 0, zw, set));
    push(z, "rs", wcomp::CHANNEL_BLOCKED);
    pull(z, 1, "r");
    success(wcomp::complete_subtask(inst, 0, task, u32_value(55)));
    event(1, task, 1);
    event(3, zw, 16);
    event(1, task, 2);
    drop_pair(z);
    guest(6, task, 0, 0, 2);
    let answer, et = wcomp::take_subtask_result(inst, 0, task);
    success(et);
    check(answer.ty == wcomp::U32 && answer.bits == 55, "child result");
    let empty, empty_err = wcomp::take_subtask_result(inst, 0, task);
    success(empty_err);
    check(empty.ty == 0, "result taken twice");
    guest(13, task, 0, 0, 0);
    let before, ebefore = wcomp::new_subtask(inst, 0);
    success(ebefore);
    guest(6, before, 0, 0, 3);
    success(wcomp::join_waitable(inst, 0, before, set));
    event(1, before, 3);
    guest(13, before, 0, 0, 0);
    let after, eafter = wcomp::new_subtask(inst, 0);
    success(eafter);
    success(wcomp::join_waitable(inst, 0, after, set));
    success(wcomp::start_subtask(inst, 0, after));
    guest(6, after, 0, 0, 4);
    let _, duplicate = wcomp::cancel_subtask(inst, 0, after);
    check(duplicate.kind == wcomp::ComponentErrorKind.Resource, "duplicate cancellation");
    check(wcomp::drop_object(inst, 0, set, true).kind == wcomp::ComponentErrorKind.Resource, "joined set dropped");
    guest(13, after, 0, 0, 0);
    event(0, 0, 0);
    success(wcomp::drop_object(inst, 0, set, true));
    inst.limits.max_resource_handles = 1;
    let _, limited = wcomp::new_reserved_future(inst, future, 0);
    check(limited.kind == wcomp::ComponentErrorKind.LimitExceeded, "pair admitted without room");
    check(inst.live_handles == 0 && inst.buffered_items == 0 && inst.channel_bytes.len == 0 && inst.events.len == 0, "async leaks");
}

// async_abi.rs checks the cleanup hook with own<T> and byte streams.
// Also exercise failed transfers, staged cancellation and late registration.
fn drop_hook_tests() {
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    let res = wcomp::fresh_resource_type_id();
    wcomp::register_type(table, res, "token", false);
    let own = wcomp::handle_type(l, res, true);
    l.fields.push(wcomp::TypeField { ty: own, .. });
    let objects = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x66, end: 1, .. });
    l.fields.push(wcomp::TypeField { ty: wcomp::U8, .. });
    let bytes = wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x66, first: 1, end: 2, .. });
    var calls: i64 = 0;
    fn cleanup(ev: wcomp::ComponentHostCall, items: const wcomp::ComponentVal[:], result: wcomp::ComponentVal&) -> wcomp::ComponentError {
        calls += 1;
        check(inst.buffered_items == 0 && inst.channels[ev.channel].reader == 0, "hook ran before close");
        if ev.id == 1 {
            check(items.len == 2, "wrong resource count");
            for i in items.len {
                let h = items[i].bits as u32;
                let rep, e = wcomp::rep(table, res, h);
                success(e);
                check(items[i].ty == own && rep == ((i+1)*10) as u32, "resource order");
                let _, drop = wcomp::drop_handle(table, res, h);
                success(drop);
            }
        } else if ev.id == 2 {
            check(items.len == 2 && items[0].bits == 112 && items[1].bits == 113, "byte drop contents");
        } else { check(ev.id == 3 && items.len == 0, "late drop hook"); }
        return wcomp::ComponentError {};
    }
    let ch, create = wcomp::new_bounded_stream(inst, objects, 2, 0);
    success(create);
    success(wcomp::stream_set_on_readable_drop(inst, ch, 1, cleanup));
    let one, e1 = wcomp::new_own(table, res, 10);
    success(e1);
    let two, e2 = wcomp::new_own(table, res, 20);
    success(e2);
    let _, absent = wcomp::push_owned(inst, ch, [one, table.next_handle]);
    check(absent.kind == wcomp::ComponentErrorKind.Resource && inst.buffered_items == 0, "missing owner accepted");
    let _, bad = wcomp::push_owned(inst, ch, [one, one]);
    check(bad.kind == wcomp::ComponentErrorKind.Resource && inst.buffered_items == 0, "duplicate owner accepted");
    let status, sent = wcomp::push_owned(inst, ch, [one, two]);
    success(sent);
    check(status == 32 && inst.buffered_items == 2, "owner count");
    let _, moved = wcomp::rep(table, res, one);
    check(moved.kind == wcomp::ComponentErrorKind.Resource, "owner not moved");
    var store = wrt::Store {};
    let third, e3 = wcomp::new_own(table, res, 30);
    success(e3);
    let blocked, staged = wcomp::push_owned(inst, ch, [third]);
    success(staged);
    check(blocked == wcomp::CHANNEL_BLOCKED, "staged owner");
    let cancelled, cancel = wcomp::cancel_channel(store, inst, ch, false);
    success(cancel);
    check(cancelled == wcomp::CHANNEL_CANCELLED && inst.buffered_items == 2, "cancel staged owner");
    let _, restored = wcomp::drop_handle(table, res, third);
    success(restored);
    success(wcomp::close_stream(inst, ch, true, cleanup));
    check(calls == 1 && table.handles.count == 0, "missing owner cleanup");
    success(wcomp::stream_set_on_readable_drop(inst, ch, 3, cleanup));
    check(calls == 2, "missing immediate callback");
    success(wcomp::close_stream(inst, ch, false, cleanup));

    let b, make = wcomp::new_bounded_stream(inst, bytes, 6, 0);
    success(make);
    success(wcomp::stream_set_on_readable_drop(inst, b, 2, cleanup));
    let code, written = wcomp::push_bytes(inst, b, "pq", cleanup);
    success(written);
    check(code == 32, "byte count");
    success(wcomp::close_stream(inst, b, true, cleanup));
    success(wcomp::close_stream(inst, b, false, cleanup));
    check(calls == 3 && inst.live_handles == 0 && inst.channel_bytes.len == 0, "stream cleanup");
}

// Two queued strings outlive their source. Releasing the first payload
// must preserve the second, even when it moved to a different reader.
fn saved_futures(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var l = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: table, .. };
    l.fields.push(wcomp::TypeField { ty: wcomp::STRING, .. });
    let ty = wcomp::intern_type(l,wcomp::RuntimeType { tag: 0x65, end: 1, .. });
    let a, ea = wcomp::new_channel(inst,ty);
    success(ea);
    let b, eb = wcomp::new_channel(inst,ty);
    success(eb);
    let c, ec = wcomp::new_channel(inst,ty);
    success(ec);
    inst.bytes.append("firstsecond");
    let blocked, ew = wcomp::resolve_future(inst,a,wcomp::ComponentVal { ty: wcomp::STRING, length: 5, .. },true);
    success(ew);
    let completed, ev = wcomp::resolve_future(inst,b,wcomp::ComponentVal { ty: wcomp::STRING, bits: 5, length: 6, .. });
    success(ev);
    check(blocked == wcomp::CHANNEL_BLOCKED && completed == 0,"string delivery status");
    inst.bytes.clear();
    success(wcomp::forward_future(inst,b,c));
    let code, cancelled = wcomp::cancel_channel(s,inst,a,false);
    success(cancelled);
    check(code == wcomp::CHANNEL_CANCELLED && inst.future_bytes.len == 6,"cancelled string");
    inst.bytes.append("new");
    let got, read = wcomp::take_future(inst,c);
    success(read);
    check(got.bits == 3 && got.length == 6 && inst.bytes == "newsecond","forwarded string");
    wcomp::close_endpoint(inst,a,true);
    wcomp::close_endpoint(inst,a,false);
    wcomp::close_endpoint(inst,b,false);
    wcomp::close_endpoint(inst,c,true);
    check(inst.live_handles == 0 && inst.buffered_items == 0 && inst.future_values.len == 0 &&
          inst.future_bytes.len == 0,"retained payload");
}

fn scheduled_children() {
    var l = wcomp::ComponentLinker {};
    var resources = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: l, resources: resources, .. };
    l.fields.push(wcomp::TypeField { ty: wcomp::STRING, .. });
    let tuple = wcomp::intern_type(l,wcomp::RuntimeType { tag: 0x6f, end: 1, .. });
    let a, ea = wcomp::schedule_subtask(inst,1);
    let b, eb = wcomp::schedule_subtask(inst,2);
    let c, ec = wcomp::schedule_subtask(inst,3);
    success(ea); success(eb); success(ec);
    check(a == b && b == c,"independent subtask ID spaces");
    var slow: i64 = 0;
    var late: u32 = 0;
    var seen: i64 = 0;
    fn poll(scope: i64, id: u32, result: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
        seen += 1;
        if scope == 1 {
            slow += 1;
            if slow == 1 {
                let _, cancel = wcomp::cancel_subtask(inst,3,c);
                success(cancel);
                success(wcomp::drop_subtask(inst,3,c));
                let fresh, start = wcomp::schedule_subtask(inst,4);
                success(start);
                late = fresh;
                return 100,wcomp::ComponentError {};
            }
        }
        check(scope == 1 || scope == 2 || scope == 4,"cancelled child was polled");
        let text = if scope == 1 { "slow" } else if scope == 2 { "fast" } else { "late" };
        result = wcomp::ComponentVal { ty: tuple, first: inst.children.len, length: 1, .. };
        inst.children.push(wcomp::ComponentVal { ty: wcomp::STRING, bits: inst.bytes.len as u64, length: text.len, .. });
        inst.bytes.append(text);
        return -1,wcomp::ComponentError {};
    }
    let turn, first = wcomp::poll_subtasks(inst,0,poll);
    success(first);
    check(turn == 0 && seen == 2 && late == c,"slot reuse must wait for next turn");
    let due, next = wcomp::poll_subtasks(inst,5,poll);
    success(next);
    check(seen == 3 && due == 100 && inst.children.len == 0 && inst.bytes.len == 0,"sibling progress");
    let done, end = wcomp::poll_subtasks(inst,100,poll);
    success(end);
    check(done == -1 && seen == 4,"timer wake");
    success(wcomp::drop_subtask(inst,2,b));
    let val, taken = wcomp::take_subtask_result(inst,1,a);
    success(taken);
    check(val.ty == tuple && inst.children[val.first].ty == wcomp::STRING && inst.bytes == "slow","retained child tuple");
    let other, delivered = wcomp::take_subtask_result(inst,4,late);
    success(delivered);
    check(other.ty == tuple && inst.bytes == "slowlate" && inst.children[other.first].bits == 4,"child compaction");
    success(wcomp::drop_subtask(inst,1,a));
    success(wcomp::drop_subtask(inst,4,late));
    check(inst.live_handles == 0 && inst.future_bytes.len == 0 && inst.future_values.len == 0,"child storage reclaimed");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    let argv = args();
    if argv.len == 4 && argv[1] == "--metered" {
        exercise(eng,argv[2],7,true,true);
        exercise(eng,argv[3],1,true,true);
        print("Native sync and async lifts passed fuel wakeups, cancellation, callback and exact budget checks");
        return;
    }
    let native = argv[1] == "--allow-precompiled";
    let offset = if native { 1 } else { 0 };
    check(argv.len == 25+offset,"expected twenty-four fixtures");
    scheduled_children();
    if !native { channel_tests(eng); drop_hook_tests(); saved_futures(eng); }
    exercise(eng,argv[1+offset],0,native);
    for i in 1..25 { exercise(eng,argv[i+offset],i,native); }
}
