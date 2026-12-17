// Inputs copied from the byte constants in Rust v0.15.0's continuation.rs.
import std;
import os;
import types.types;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host;
import runtime.externals;
import runtime.gc;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("continuations: ", label); exit(1); }
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, fixture: const u8[:]) -> i64 {
    wrt::store_init(s, eng);
    var path: u8[>..] = [];
    format(path, "tests/fixtures/continuations/", fixture, ".wasm");
    var bytes: u8[>..] = [];
    require(read_file(path, bytes), "fixture");
    let mid, err = wrt::engine_compile_module(eng, bytes);
    require(wtype::err_is_ok(err), "compile");
    if fixture == "gc" {
        let empty: wtype::ValType[>..] = [];
        let e = wrt::store_add_host_func(eng, s, "env", "collect", 0, 0, empty, empty);
        require(wtype::err_is_ok(e), "register");
    }
    let inst, e = wrt::instantiate_module(eng, s, mid);
    require(wtype::err_is_ok(e), "instantiate");
    return inst;
}

fn invoke(eng: wrt::Engine&, s: wrt::Store&, i: i64, name: const u8[:]) -> wrt::RunOutcome {
    let f, ok = wrt::store_instance_export(s, i, name);
    require(ok, "missing export");
    let empty: wtype::Value[>..] = [];
    return wrt::invoke_func_with_host(eng, s, f.addr, empty) { k, id =>
        require(k == 0 && id == 0, "collector identity");
        let stats, e = wrt::store_collect(s);
        require(wtype::err_is_ok(e) && stats.live >= 2, "detached local");
        wtype::err_ok()
    };
}

fn check_result(s: const wrt::Store&, out: wrt::RunOutcome, expected: i32) {
    if out.kind != wrt::OutcomeKind.Returned || out.results_len != 1 || s.last_results[out.results_start] != wtype::val_i32(expected) {
        print("expected ", expected, " got ", out.kind, " ", out.err.msg); exit(1);
    }
}

fn guest(eng: wrt::Engine&, fixture: const u8[:], expected: i32) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, fixture);
    let out = invoke(eng, s, i, "run");
    check_result(s, out, expected);
    if fixture == "generator" {
        let bound = invoke(eng, s, i, "bound");
        check_result(s, bound, 19);
        let twice = invoke(eng, s, i, "twice");
        require(twice.err.kind == wtype::ErrorKind.Trap, "second resume");
    }
    let stats, err = wrt::store_collect(s);
    require(wtype::err_is_ok(err) && stats.live == 0 && wrt::continuation_bytes(s) == 0, "unreachable continuations");
}

fn unhandled(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    let out = invoke(eng, s, i, "run");
    require(out.kind == wrt::OutcomeKind.Suspended && out.results_len == 1 && s.last_results[out.results_start] == wtype::val_i32(7), "suspension payload");
    let token = wtype::val_ref(out.continuation);
    let stats, err = wrt::store_collect(s);
    require(wtype::err_is_ok(err) && stats.live == 1, "suspension published");
    let resume, ok = wrt::store_instance_export(s, i, "resume");
    require(ok, "resume export");
    let resumed = wrt::invoke_func(eng, s, resume.addr, [token]);
    require(resumed.kind == wrt::OutcomeKind.Returned, "resume unhandled suspension");
    check_result(s, resumed, 9);
}

fn release_cycles(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    s.limits.max_continuation_bytes = 0;
    let failed = invoke(eng, s, i, "run");
    require(failed.err.kind == wtype::ErrorKind.ResourceLimit && s.conts.len == 0
        && wrt::continuation_bytes(s) == 0, "capture byte limit");
    s.limits.max_continuation_bytes = 1048576;
    let first = invoke(eng,s,i,"run");
    require(first.kind == wrt::OutcomeKind.Suspended && first.results_len == 1
        && wrt::continuation_bytes(s) > wrt::continuation_header(0)
        && wrt::continuation_ready(s,first.continuation).kind == wtype::ErrorKind.None, "captured after limit");
    wrt::release_published(s,[s.last_results[first.results_start],wtype::val_ref(first.continuation)]);
    let dropped,ec = wrt::store_collect(s);
    require(wtype::err_is_ok(ec) && dropped.live == 0 && wrt::continuation_bytes(s) == 0, "drop without root");
    for _ in 64 {
        let out = invoke(eng, s, i, "run");
        require(out.kind == wrt::OutcomeKind.Suspended && out.results_len == 1, "repeated suspension");
        let v = wtype::val_ref(out.continuation);
        var token, e = wrt::root_value(s, v);
        require(wtype::err_is_ok(e), "register suspension");
        wrt::release_published(s, [s.last_results[out.results_start],v]);
        let kept, ok = wrt::store_collect(s);
        require(wtype::err_is_ok(ok) && kept.live == 1 && wrt::continuation_ready(s, v.ref_val).kind == wtype::ErrorKind.None, "suspension token");
        wrt::store_cancel(s);
        let cancelled = invoke(eng, s, i, "run");
        require(cancelled.err.kind == wtype::ErrorKind.ResourceLimit && cancelled.err.msg == "execution cancelled", "cancel");
        wrt::store_reset_cancellation(s);
        require(wrt::release_root(s, token).kind == wtype::ErrorKind.None, "release token");
        let stats, collected = wrt::store_collect(s);
        require(wtype::err_is_ok(collected) && stats.live == 0 && s.conts.len == s.cont_free.len
            && s.cont_frames.len == 0 && s.cont_vals.len == 0 && s.cont_labels.len == 0 && s.active_roots.len == 0
            && wrt::continuation_bytes(s) == 0 && wrt::gc_payload_bytes(s) == 0,
            "release after cancellation");
        require(!wrt::continuation_valid(s, v.ref_val), "stale after release");
    }
    require(s.conts.len == 1, "same slot reused");
}

fn resume_fuel(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    s.limits.has_fuel = true;
    s.limits.fuel = 2;
    let out = invoke(eng, s, i, "run");
    require(out.kind == wrt::OutcomeKind.Suspended, "suspend with fuel");
    s.limits.fuel = 100;
    let resume, ok = wrt::store_instance_export(s, i, "resume");
    require(ok, "resume export");
    let ret = wrt::invoke_func(eng, s, resume.addr, [wtype::val_ref(out.continuation)]);
    require(ret.err.kind == wtype::ErrorKind.ResourceLimit && find(ret.err.msg, "fuel") >= 0, "saved fuel");
}

fn foreign_function(eng: wrt::Engine&) {
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a, eng);
    wrt::store_init(b, eng);
    let empty: wtype::ValType[>..] = [];
    let refs: wtype::ValType[1] = [wtype::vt_funcref()];
    let f, e = wrt::store_create_host_func(eng, a, 0, 0, empty, empty);
    let id, ei = wrt::store_create_host_func(eng, b, 0, 0, refs, refs);
    require(wtype::err_is_ok(e) && wtype::err_is_ok(ei) && f == id, "host identity slots");
    let error = wrt::invoke_func_with_host(eng, b, id, [wtype::val_ref(wrt::store_func_ref(a, f))]) { k, h =>
        let _ = k; let _ = h;
        wtype::err_ok()
    };
    require(error.err.kind == wtype::ErrorKind.Host && error.err.msg == "foreign or stale handle", "reject foreign function");
}

fn filtered_roots(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    s.limits.max_gc_bytes = 208;
    let empty: wtype::Value[>..] = [];
    let obj, ok = wrt::gc_alloc_struct(eng, s, 0, 0, empty, false, wtype::RefVal {});
    require(wtype::err_is_ok(ok), "allocate object");
    var locals: wtype::Value[>..] = [];
    var operands: wtype::Value[>..] = [];
    locals.resize(512, wtype::val_i64(7));
    locals[250] = wtype::val_ref(obj);
    operands.resize(256, wtype::val_i32(9));
    let idx, e = wrt::reserve_continuation(s, wrt::ContRec {}, operands, locals);
    require(wtype::err_is_ok(e) && s.gc_objs[s.conts[idx].gc_slot].fields_len == 1 && s.gc_bytes == 192, "traceable roots only");
    require(s.gc_vals[s.gc_objs[s.conts[idx].gc_slot].fields_start] == wtype::val_ref(obj), "captured reference identity");
    var refs: wtype::Value[>..] = [];
    refs.resize(64, wtype::val_ref(obj));
    let _, too_many = wrt::reserve_continuation(s, wrt::ContRec {}, empty, refs);
    require(too_many.kind == wtype::ErrorKind.ResourceLimit && s.conts.len == 1, "GC budget before capture");
}

fn reservation(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let inst = instantiate(eng, s, "generator");
    let f = wrt::store_inst_func(s, inst, 2);
    let empty: wtype::Value[>..] = [];
    let idx, e = wrt::reserve_continuation(s, wrt::ContRec { func_addr: f, mod_id: s.instances[inst].mod_id, type_idx: 1, .. }, empty, empty);
    require(wtype::err_is_ok(e), "fresh continuation");
    s.limits.max_call_depth = 0;
    var event = wrt::RunOutcome {};
    let failed = wrt::install_segment(eng, s, idx, -1, 0, false, event) { k, id =>
        let _ = k; let _ = id;
        wrt::stack_result(wtype::err_ok())
    };
    let token = wrt::continuation_ref(s,idx,1);
    require(failed.kind == wtype::ErrorKind.ResourceLimit
        && wrt::continuation_ready(s,token.ref_val).kind == wtype::ErrorKind.None, "reservation failure leaves continuation ready");
}

fn forward(eng: wrt::Engine&, s: wrt::Store&, host: u32, result: wrt::RunOutcome) -> wrt::RunOutcome {
    let empty: wtype::Value[>..] = [];
    return wrt::invoke_func_with_outcome(eng, s, host, empty) { k, id =>
        let _ = k; let _ = id;
        result
    };
}

fn reject(eng: wrt::Engine&, s: wrt::Store&, host: u32, result: wrt::RunOutcome, label: const u8[:]) {
    let out = forward(eng, s, host, result);
    require(out.kind == wrt::OutcomeKind.Error && out.err.kind == wtype::ErrorKind.Host
        && s.active_roots.len == 0 && s.stack.len == 0, label);
}

fn host_suspension(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    let out = invoke(eng, s, i, "run");
    let empty: wtype::ValType[>..] = [];
    let host, ok = wrt::store_create_host_func(eng, s, 0, 0, empty, [wtype::vt_i32()]);
    require(wtype::err_is_ok(ok), "forwarder");
    let ret = forward(eng, s, host, out);
    require(ret.kind == wrt::OutcomeKind.Suspended && ret.continuation == out.continuation
        && ret.tag == out.tag && s.last_results[ret.results_start] == wtype::val_i32(7), "host forward");
    var other = wrt::Store {};
    let j = instantiate(eng, other, "unhandled");
    let foreign = invoke(eng, other, j, "run");
    var bad = out;
    bad.continuation = foreign.continuation;
    reject(eng, s, host, bad, "foreign continuation");
    bad = out;
    bad.tag = foreign.tag;
    reject(eng, s, host, bad, "foreign tag");
    bad = out;
    bad.results_len = 0;
    reject(eng, s, host, bad, "payload count");
    bad = out;
    bad.results_start = s.last_results.len;
    s.last_results.push(wtype::val_i64(7));
    reject(eng, s, host, bad, "payload type");
    let no_values: wtype::Value[>..] = [];
    let obj, eo = wrt::gc_alloc_struct(eng, s, s.instances[i].mod_id, 0, no_values, false, wtype::RefVal {});
    require(wtype::err_is_ok(eo), "fake continuation");
    bad = out;
    bad.continuation = obj;
    reject(eng, s, host, bad, "ordinary GC object");
    let _, ec = wrt::store_collect(s);
    require(wtype::err_is_ok(ec), "collect stale ref");
    reject(eng, s, host, bad, "stale GC object");
    let wrong, ew = wrt::store_create_tag(s, [wtype::vt_funcref()], [wtype::vt_i32()]);
    require(wtype::err_is_ok(ew), "reference tag");
    bad = out;
    bad.tag = wrong;
    bad.results_start = s.last_results.len;
    s.last_results.push(wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.Extern))));
    reject(eng, s, host, bad, "payload heap type");
    let tag, et = wrt::store_create_tag(s, [wtype::vt_i32()], [wtype::vt_i64()]);
    require(wtype::err_is_ok(et), "different tag");
    bad = out;
    bad.tag = tag;
    reject(eng, s, host, bad, "resume argument type");
    let wrong_host, eh = wrt::store_create_host_func(eng, s, 0, 1, empty, [wtype::vt_i64()]);
    require(wtype::err_is_ok(eh), "different host");
    reject(eng, s, wrong_host, out, "resume result type");
    let resume, exists = wrt::store_instance_export(s, i, "resume");
    require(exists, "resume");
    let resumed = wrt::invoke_func(eng, s, resume.addr, [wtype::val_ref(out.continuation)]);
    check_result(s, resumed, 9);
    reject(eng, s, host, out, "consumed continuation");
    let forwarded = forward(eng, s, host, resumed);
    check_result(s, forwarded, 9);
}

fn nested_host(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    let empty: wtype::ValType[>..] = [];
    let args: wtype::Value[>..] = [];
    let host, ok = wrt::store_create_host_func(eng, s, 0, 0, empty, [wtype::vt_i32()]);
    require(wtype::err_is_ok(ok), "nested forwarder");
    wrt::store_define_link(s, "h", "f", wrt::ExternVal { addr: host, .. });
    let bytes: u8[>..] = [0,97,115,109,1,0,0,0,1,5,1,96,0,1,127,2,7,1,1,'h',1,'f',0,0,
        3,2,1,0,7,5,1,1,'f',0,1,10,6,1,4,0,16,0,11];
    let m, e = wrt::engine_compile_module(eng, bytes);
    require(wtype::err_is_ok(e), "nested module");
    let outer, ei = wrt::instantiate_module(eng, s, m);
    require(wtype::err_is_ok(ei), "nested instance");
    let f, found = wrt::store_instance_export(s, outer, "f");
    require(found, "outer export");
    let out = wrt::invoke_func_with_outcome(eng, s, f.addr, args) { k, id =>
        let _ = k; let _ = id;
        invoke(eng, s, i, "run")
    };
    require(out.err.kind == wtype::ErrorKind.Host && out.err.msg == "host suspension cannot cross an active guest call"
        && s.frames.len == 0 && s.active_roots.len == 0 && s.stack.len == 0, "nested host suspension");
    let tag, et = wrt::store_create_tag(s, [wtype::vt_i32()], empty);
    let ex, ee = wrt::store_create_exception(eng, s, tag, [wtype::val_i32(23)]);
    require(wtype::err_is_ok(et) && wtype::err_is_ok(ee), "host exception");
    let thrown = wrt::RunOutcome { kind: wrt::OutcomeKind.Exception, exception: ex, .. };
    let direct = forward(eng, s, host, thrown);
    let guest = forward(eng, s, f.addr, thrown);
    require(direct.kind == wrt::OutcomeKind.Exception && direct.exception == ex
        && guest.kind == wrt::OutcomeKind.Exception && guest.exception == ex, "host throw");
    s.limits.has_fuel = true;
    s.limits.fuel = 2;
    let handled = wrt::invoke_func_with_outcome(eng, s, f.addr, args) { k, id =>
        let _ = k; let _ = id;
        let inner = forward(eng, s, f.addr, thrown);
        require(inner.kind == wrt::OutcomeKind.Exception && s.frames.len == 1, "caller still active");
        s.stack.push(wtype::val_i32(42));
        wrt::stack_result(wtype::err_ok())
    };
    check_result(s, handled, 42);
    var invalid = thrown;
    invalid.exception.gen += 1;
    reject(eng, s, host, invalid, "invalid exception");
}

fn call_export(eng: wrt::Engine&, s: wrt::Store&, inst: i64, name: const u8[:], arguments: const wtype::Value[:]) -> wrt::RunOutcome {
    let f, ok = wrt::store_instance_export(s, inst, name);
    require(ok, "boundary export");
    return wrt::invoke_func(eng, s, f.addr, arguments);
}

fn boundary(eng: wrt::Engine&, path: const u8[:]) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    var bytes: u8[>..] = [];
    require(read_file(path, bytes), "boundary fixture");
    let mid, err = wrt::engine_compile_module(eng, bytes);
    require(wtype::err_is_ok(err), "boundary compile");
    let inst, ei = wrt::instantiate_module(eng, s, mid);
    require(wtype::err_is_ok(ei), "boundary instantiate");

    // T141. Bind in two separate guest calls, collecting between binds.
    let a = invoke(eng, s, inst, "new");
    require(a.kind == wrt::OutcomeKind.Returned, "cont.new");
    let old = s.last_results[a.results_start];
    let b = call_export(eng, s, inst, "first", [old]);
    require(b.kind == wrt::OutcomeKind.Returned && wrt::continuation_ready(s, old.ref_val).kind == wtype::ErrorKind.Trap, "first bind");
    let mid_ref = s.last_results[b.results_start];
    let _, collected = wrt::store_collect(s);
    require(wtype::err_is_ok(collected), "collect between binds");
    let c = call_export(eng, s, inst, "second", [mid_ref]);
    require(c.kind == wrt::OutcomeKind.Returned && wrt::continuation_ready(s, mid_ref.ref_val).kind == wtype::ErrorKind.Trap, "second bind");
    let ready = s.last_results[c.results_start];
    let bound = s.conts[ready.ref_val.idx];
    require(bound.bound_len == 2 && s.cont_vals[bound.bound_start] == wtype::val_i32(11)
        && s.cont_vals[bound.bound_start+1] == wtype::val_i32(22), "bound order");
    let retry = call_export(eng, s, inst, "first", [old]);
    require(retry.err.kind == wtype::ErrorKind.Trap, "repeated bind");
    let final = call_export(eng, s, inst, "resume", [ready]);
    check_result(s, final, -11);
    wrt::release_published(s, [old, mid_ref, ready]);

    // T145. Throw an exception into the other module's suspended frames.
    let out = invoke(eng, s, i, "run");
    let empty: wtype::ValType[>..] = [];
    let tag, et = wrt::store_create_tag(s, [wtype::vt_i32()], empty);
    let ex, ee = wrt::store_create_exception(eng, s, tag, [wtype::val_i32(23)]);
    require(wtype::err_is_ok(et) && wtype::err_is_ok(ee), "exception");
    let token = wtype::val_ref(out.continuation);
    let thrown = call_export(eng, s, inst, "inject", [wtype::val_ref(ex), token]);
    require(thrown.kind == wrt::OutcomeKind.Exception && thrown.exception == ex
        && s.frames.len == 0 && wrt::continuation_ready(s, out.continuation).kind == wtype::ErrorKind.Trap, "resume_throw_ref");
    wrt::release_published(s, [token, wtype::val_ref(ex), wtype::val_ref(thrown.exception)]);
    let stats, ec = wrt::store_collect(s);
    require(wtype::err_is_ok(ec) && stats.live == 0 && s.cont_frames.len == 0
        && wrt::continuation_bytes(s) == 0 && !wrt::exception_valid(s, ex), "release thrown segment");
}

fn rejected_reference(s: wrt::Store&, r: wtype::RefVal) {
    let v = wtype::val_ref(r);
    let _,err = wrt::gc_root(s,r);
    let _,matches = wrt::reference_matches(s,v,wtype::heap_abstract(wtype::HeapKind.Cont));
    let _,_,identity = wrt::extern_identity(s,v);
    let _,root = wrt::root_value(s,v);
    require(err.kind == wtype::ErrorKind.Host && matches.kind == err.kind && identity.kind == err.kind
        && root.kind == err.kind && matches.msg == err.msg && identity.msg == err.msg && root.msg == err.msg,
        "rejected continuation identity");
    print(err.msg);
}

fn snapshot(s: wrt::Store&, phase: const u8[:]) {
    let stats,e = wrt::store_collect(s);
    require(wtype::err_is_ok(e), "continuation collection");
    print(phase," ",stats.live," ",stats.reclaimed," ",wrt::continuation_bytes(s)," ",wrt::gc_payload_bytes(s));
}

fn rejected_uses(eng: wrt::Engine&, s: wrt::Store&, inst: i64, out: wrt::RunOutcome, bad: wtype::Value) {
    let empty: wtype::ValType[>..] = [];
    let host,eh = wrt::store_create_host_func(eng,s,0,0,empty,[wtype::vt_i32()]);
    let exception,et = wrt::store_create_tag(s,[wtype::vt_i32()],empty);
    let gt = wtype::GlobalType { value: wtype::vt_i32(),mutable: true };
    let global,eg = wrt::store_create_global(eng,s,gt,wtype::val_i32(1));
    let table,ea = wrt::store_create_table(s,wtype::TableType { element: wtype::RefType {
        nullable: true,heap: wtype::heap_abstract(wtype::HeapKind.Any) },limits: wtype::Limits { min: 1, .. }, .. });
    require(wtype::err_is_ok(eh) && wtype::err_is_ok(et) && wtype::err_is_ok(eg)
        && wtype::err_is_ok(ea), "host resources");
    var suspend = out;
    suspend.results_start = s.last_results.len;
    s.last_results.push(bad);
    let result = wrt::RunOutcome { kind: wrt::OutcomeKind.Returned,results_start: suspend.results_start,results_len: 1, .. };
    let _,ex = wrt::store_create_exception(eng,s,exception,[bad]);
    let _,init = wrt::store_create_global(eng,s,gt,bad);
    for err in [call_export(eng,s,inst,"resume",[bad]).err,call_export(eng,s,inst,"resume",[bad,bad]).err,
        forward(eng,s,host,result).err,forward(eng,s,host,suspend).err,ex,init,
        wrt::store_set_global(eng,s,global,bad),wrt::store_write_table(eng,s,table,0,bad)] {
        require(err.kind == wtype::ErrorKind.Host, "reject stale continuation");
        print("rejected ",err.msg);
    }
}

// P079 alternates deep and shallow captures in one Store. Keep only a
// clone of the object root through resume, then exercise the recycled slot.
fn root_cycles(eng: wrt::Engine&, directory: const u8[:]) {
    var s = wrt::Store {};
    var foreign = wrt::Store {};
    wrt::store_init(s,eng);
    wrt::store_init(foreign,eng);
    var instances: i64[>..] = [];
    for depth in [32,0] {
        var path: u8[>..] = [];
        format(path,directory,"/depth_",depth,".wasm");
        var bytes: u8[>..] = [];
        require(read_file(path,bytes), "read depth fixture");
        let m,ec = wrt::engine_compile_module(eng,bytes);
        require(wtype::err_is_ok(ec), "compile depth fixture");
        let inst,ei = wrt::instantiate_module(eng,s,m);
        require(wtype::err_is_ok(ei), "instantiate depth fixture");
        instances.push(inst);
    }
    var previous = wtype::RefVal {};
    for round in 4 {
        let inst = instances[round % 2];
        let out = invoke(eng,s,inst,"run");
        require(out.kind == wrt::OutcomeKind.Suspended && out.results_len == 1
            && s.last_results[out.results_start] == wtype::val_i32(7), "depth fixture payload");
        snapshot(s,"published");
        var token,e = wrt::gc_root(s,out.continuation);
        if !wtype::err_is_ok(e) { print("gc_root ",e.msg); exit(1); }
        rejected_reference(foreign,out.continuation);
        if round > 0 {
            rejected_reference(s,previous);
            rejected_uses(eng,s,inst,out,wtype::val_ref(previous));
        }
        var other,cloned = wrt::clone_root(s,token);
        require(wtype::err_is_ok(cloned), "clone continuation");
        let v = wtype::val_ref(out.continuation);
        wrt::release_published(s,[s.last_results[out.results_start],v]);
        require(wrt::release_root(s,token).kind == wtype::ErrorKind.None, "release original");
        snapshot(s,"cloned");
        let saved,valid = wrt::rooted_value(s,other);
        require(wtype::err_is_ok(valid) && saved == v, "cloned identity");
        let ret = call_export(eng,s,inst,"resume",[saved]);
        require(ret.kind == wrt::OutcomeKind.Returned && ret.results_len == 1
            && s.last_results[ret.results_start].kind == wtype::ValKind.I32, "resume from object root");
        print("returned ",s.last_results[ret.results_start].lo);
        snapshot(s,"consumed");
        let cont,ce = wrt::reference_matches(s,v,wtype::heap_abstract(wtype::HeapKind.Cont));
        let any,ae = wrt::reference_matches(s,v,wtype::heap_abstract(wtype::HeapKind.Any));
        let _,external,ee = wrt::extern_identity(s,v);
        require(cont && !any && !external && wtype::err_is_ok(ce) && wtype::err_is_ok(ae)
            && wtype::err_is_ok(ee), "consumed identity");
        require(wrt::release_root(s,other).kind == wtype::ErrorKind.None, "release clone");
        snapshot(s,"released");
        require(s.conts.len == s.cont_free.len, "continuation registry empty");
        rejected_reference(s,out.continuation);
        previous = out.continuation;
    }
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    guest(eng, "generator", 9);
    guest(eng, "nested", 39);
    guest(eng, "throw", 29);
    guest(eng, "gc", 77);
    guest(eng, "switch", 9);
    unhandled(eng);
    host_suspension(eng);
    nested_host(eng);
    let argv = args();
    boundary(eng, argv[1]);
    resume_fuel(eng);
    release_cycles(eng);
    foreign_function(eng);
    filtered_roots(eng);
    reservation(eng);
    if argv.len > 2 { root_cycles(eng,argv[2]); }
}
