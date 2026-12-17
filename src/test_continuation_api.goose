// Host-visible outcomes from Rust performance tests p022, p024, p065 and p116 through p120.
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.cursor;
import runtime.invoke;
import runtime.host;
import runtime.gc;

let EMPTY: wtype::Value[0] = [];

fn expect(err: wtype::Error) {
    if !wtype::err_is_ok(err) { print(err.kind," ",err.msg); exit(1); }
}

fn charge(j: i64) -> i64 {
    let n,ok = parse_int(args()[2+j]);
    assert(ok && n > 0);
    return n;
}

fn check_bytes(s: const wrt::Store&, expected: i64) {
    let n = wrt::continuation_bytes(s);
    if n != expected { print("bytes ",n," expected ",expected); exit(1); }
}

fn load(eng: wrt::Engine&, s: wrt::Store&, name: const u8[:]) -> i64 {
    var path: u8[>..] = [];
    format(path,args()[1],"/",name,".wasm");
    var bytes: u8[>..] = [];
    assert(read_file(path,bytes));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    return inst;
}

fn tag(s: const wrt::Store&, inst: i64, name: const u8[:]) -> wrt::HostHandle {
    let h,e = wrt::store_export_handle(s,inst,name);
    expect(e);
    return h;
}

fn call(eng: wrt::Engine&, s: wrt::Store&, inst: i64, name: const u8[:], arguments: const wtype::Value[:]) -> wrt::RunOutcome {
    let f,e = wrt::store_export_func(s,inst,name);
    expect(e);
    return wrt::invoke_handle_with_outcome(eng,s,f,arguments) { k,id =>
        assert(k == 1 && id == 2);
        wrt::stack_result(wtype::err_new(wtype::ErrorKind.Host,"deliberate host failure"))
    };
}

fn value(s: const wrt::Store&, out: wrt::RunOutcome) -> wtype::Value {
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1);
    return s.last_results[out.results_start];
}

fn collect(s: wrt::Store&, live: i64) {
    let stats,e = wrt::store_collect(s);
    expect(e);
    assert(stats.live == live);
}

fn keep(s: wrt::Store&, v: wtype::Value) -> wrt::RootToken {
    let token,e = wrt::root_value(s,v);
    expect(e);
    wrt::release_published(s,[v]);
    return token;
}

fn cleanup(s: wrt::Store&, token: wrt::RootToken&) {
    expect(wrt::release_root(s,token));
    collect(s,0);
    check_bytes(s,0);
    assert(s.gc_bytes == 0);
}

fn resource(out: wrt::RunOutcome, message: const u8[:]) {
    if out.err.kind != wtype::ErrorKind.ResourceLimit || out.err.msg != message {
        print("expected ",message,", got ",out.kind," ",out.err.msg);
        exit(1);
    }
}

fn configure(fuel: i64) -> wtype::Config {
    var cfg = wtype::config_all_phase3();
    if fuel >= 0 { cfg.limits.has_fuel = true; cfg.limits.fuel = fuel as u64; }
    return cfg;
}

fn request(eng: const wrt::Engine&, s: wrt::Store&, inst: i64, name: const u8[:], pc: i64) {
    let f,e = wrt::store_export_func(s,inst,name);
    expect(e);
    expect(wrt::request_materialization_roundtrip(eng,s,f,pc));
}

fn check_snapshot(s: const wrt::Store&, inst: i64, pc: i64) {
    var d = wrt::DiagnosticSnapshot {};
    assert(wrt::execution_snapshot(s,d) && wrt::materialization_roundtrips(s) == 1);
    assert(d.cursor.instance == inst && d.cursor.source_pc == pc && d.pending_boundary_charged);
    assert(!d.has_fuel);
}

fn cross(mode: const u8[:], fuel: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = configure(fuel);
    if mode == "limited" { cfg.limits.max_continuation_bytes = charge(0); }
    if mode == "short" { cfg.limits.max_continuation_bytes = charge(0)-1; }
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let provider = load(eng,s,"p118/provider");
    let yield_tag = tag(s,provider,"yield");
    wrt::store_define_link(s,"provider","yield",wrt::ExternVal {kind: yield_tag.kind,addr: yield_tag.addr});
    let none: wtype::ValType[0] = [];
    expect(wrt::store_add_host_func(eng,s,"env","fail",1,2,none,none));
    let inst = load(eng,s,"p118/consumer");
    fn run(name: const u8[:], inputs: const wtype::Value[:]) -> wrt::RunOutcome {
        call(eng,s,inst,name,inputs)
    }
    let observe = mode == "plain" && fuel < 0;
    if observe { request(eng,s,inst,"run",4); }
    let out = run("run",EMPTY);
    if observe { check_snapshot(s,inst,4); }
    if mode == "short" || (fuel >= 0 && fuel < 5) {
        resource(out,if mode == "short" { "continuation byte budget" } else { "fuel exhausted" });
        check_bytes(s,0);
        return;
    }
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Suspended && out.tag == yield_tag && out.results_len == 0);
    check_bytes(s,charge(0));
    let v = wtype::val_ref(out.continuation);
    var root = keep(s,v);
    collect(s,1);
    let made = run("make",EMPTY);
    let obj = value(s,made);
    var obj_root = wrt::RootToken {};
    if mode == "limited" {
        obj_root = keep(s,obj);
        let fail = run("host_failure",[v,obj]);
        assert(fail.err.kind == wtype::ErrorKind.Host && fail.err.msg == "deliberate host failure");
        check_bytes(s,charge(0));
        collect(s,2);
        resource(run("bind",[v,obj]),"continuation byte budget");
        check_bytes(s,charge(0));
        collect(s,2);
        wrt::store_cancel(s);
        resource(run("bind",[v,obj]),"execution cancelled");
        check_bytes(s,charge(0));
        wrt::store_reset_cancellation(s);
    } else if mode == "bind" {
        let binding = run("bind",[v,obj]);
        let bound = value(s,binding);
        check_bytes(s,charge(1));
        var token = keep(s,bound);
        wrt::release_published(s,[obj]);
        expect(wrt::release_root(s,root));
        collect(s,2);
        check_bytes(s,charge(2));
        let res = run("resume_bound",[bound]);
        assert(value(s,res) == obj);
        check_bytes(s,charge(3));
        let get = run("get",[obj]);
        assert(value(s,get) == wtype::val_i32(77));
        assert(run("resume_bound",[bound]).err.kind == wtype::ErrorKind.Trap);
        wrt::release_published(s,[obj]);
        cleanup(s,token);
        return;
    } else { wrt::release_published(s,[obj]); }
    let res = run("resume",[v,obj]);
    if fuel >= 0 && fuel < 7 { resource(res,"fuel exhausted"); }
    else {
        assert(value(s,res) == obj);
        let get = run("get",[obj]);
        assert(value(s,get) == wtype::val_i32(77));
    }
    check_bytes(s,charge(5));
    assert(run("resume",[v,obj]).err.kind == wtype::ErrorKind.Trap);
    wrt::release_published(s,[obj]);
    if mode == "limited" { expect(wrt::release_root(s,obj_root)); }
    cleanup(s,root);
}

fn foreign(v: wtype::Value) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(-1)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p119/resume-throw");
    let out = call(eng,s,inst,"resume_throw",[v,wtype::val_i32(31)]);
    assert(out.err.kind == wtype::ErrorKind.Host);
}

fn throwing(mode: const u8[:], fuel: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(fuel)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p119/resume-throw");
    fn run(name: const u8[:], inputs: const wtype::Value[:]) -> wrt::RunOutcome {
        call(eng,s,inst,name,inputs)
    }
    let caught = mode == "caught";
    let out = run(if caught { "run_caught" } else { "run_plain" },EMPTY);
    if fuel >= 0 && fuel < (if caught { 10 } else { 5 }) {
        resource(out,"fuel exhausted");
        check_bytes(s,0);
        return;
    }
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Suspended && out.results_len == 0);
    let v = wtype::val_ref(out.continuation);
    var root = keep(s,v);
    collect(s,1);
    check_bytes(s,charge(if caught { 6 } else { 4 }));
    if mode == "foreign" { foreign(v); cleanup(s,root); return; }
    let arg = wtype::val_i32(if caught { 29 } else if mode == "plain" { 23 } else { 31 });
    if mode == "unhandled" {
        wrt::store_cancel(s);
        resource(run("resume_throw",[v,arg]),"execution cancelled");
        check_bytes(s,charge(4));
        wrt::store_reset_cancellation(s);
    }
    let action = if mode == "plain" { "resume" } else if mode == "local" { "resume_throw_caught_here" } else { "resume_throw" };
    let observe = mode == "plain" && fuel < 0;
    if observe { request(eng,s,inst,"run_plain",5); }
    let res = run(action,[v,arg]);
    if observe { check_snapshot(s,inst,5); }
    check_bytes(s,charge(if caught { 7 } else { 5 }));
    if mode == "unhandled" {
        assert(res.kind == wrt::OutcomeKind.Exception);
        let actual,et = wrt::store_exception_tag(s,res.exception);
        expect(et);
        assert(actual == tag(s,inst,"failure"));
        var payload: wtype::Value[>..] = [];
        expect(wrt::store_exception_payload(s,res.exception,payload));
        assert(payload.len == 1 && payload[0] == arg);
        wrt::release_published(s,[wtype::val_ref(res.exception)]);
    } else if fuel >= 0 && fuel < (if caught { 13 } else { 7 }) {
        resource(res,"fuel exhausted");
    } else { assert(value(s,res) == arg); }
    assert(run(action,[v,arg]).err.kind == wtype::ErrorKind.Trap);
    cleanup(s,root);
    if mode == "unhandled" {
        let _,err = wrt::store_exception_tag(s,res.exception);
        assert(!wtype::err_is_ok(err));
        assert(run(action,[v,arg]).err.kind == wtype::ErrorKind.Host);
    } else if mode == "local" {
        let again = run("run_plain",EMPTY);
        assert(again.kind == wrt::OutcomeKind.Suspended);
        var token = keep(s,wtype::val_ref(again.continuation));
        cleanup(s,token);
    }
}

// A frame-budget failure occurs before transfer. A label-budget failure
// occurs after transfer, so a second attempt sees a consumed continuation.
fn install_limit(depth: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = configure(-1);
    cfg.limits.max_call_depth = depth;
    cfg.limits.max_store_memory_bytes = if depth == 2 { 4096 } else { 128 };
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p119/resume-throw");
    let out = call(eng,s,inst,"run_caught",EMPTY);
    assert(out.kind == wrt::OutcomeKind.Suspended);
    let v = wtype::val_ref(out.continuation);
    var root = keep(s,v);
    collect(s,1);
    check_bytes(s,charge(6));
    let action = if depth == 2 { "resume_throw" } else { "resume_throw_caught_here" };
    for j in 2 {
        let failed = call(eng,s,inst,action,[v,wtype::val_i32(29)]);
        if depth == 2 {
            resource(failed,"continuation frame budget");
            check_bytes(s,charge(6));
        } else {
            if j == 0 { resource(failed,"active control labels limit"); }
            else { assert(failed.err.kind == wtype::ErrorKind.Trap); }
            check_bytes(s,charge(7));
        }
    }
    cleanup(s,root);
}

fn fresh(inject: bool) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(-1)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var bytes: u8[>..] = [];
    assert(read_file(args()[args().len-1],bytes));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let base: i64 = if inject { 12 } else { 8 };
    let start = call(eng,s,inst,"new",EMPTY);
    let a = value(s,start);
    collect(s,1);
    check_bytes(s,charge(base));
    let first = call(eng,s,inst,"first",[a]);
    let b = value(s,first);
    collect(s,2);
    check_bytes(s,charge(base+1));
    if inject {
        let none: wtype::ValType[0] = [];
        let t,et = wrt::store_create_tag(s,none,none);
        expect(et);
        let ex,ee = wrt::store_create_exception(eng,s,t,EMPTY);
        expect(ee);
        let thrown = call(eng,s,inst,"inject",[wtype::val_ref(ex),b]);
        assert(thrown.kind == wrt::OutcomeKind.Exception && thrown.exception == ex);
        let _,e = wrt::store_collect(s);
        expect(e);
        check_bytes(s,charge(base+2));
        wrt::release_published(s,[wtype::val_ref(ex),wtype::val_ref(ex)]);
    } else {
        let second = call(eng,s,inst,"second",[b]);
        let ready = value(s,second);
        collect(s,3);
        check_bytes(s,charge(base+2));
        let final = call(eng,s,inst,"resume",[ready]);
        assert(value(s,final) == wtype::val_i32(-11));
        collect(s,3);
        check_bytes(s,charge(base+3));
        wrt::release_published(s,[ready]);
    }
    wrt::release_published(s,[a,b]);
    collect(s,0);
    check_bytes(s,0);
}

// p116 releases the only host publication before the call. The guest
// locals must keep the reference live even during reentrant invocation.
fn active_local(mode: const u8[:], fuel: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(fuel)));
    var s = wrt::Store {};
    fn setup(store: wrt::Store&) -> i64 {
        wrt::store_init(store,eng);
        let none: wtype::ValType[0] = [];
        expect(wrt::store_add_host_func(eng,store,"env","collect",3,4,none,none));
        return load(eng,store,"p115/gc-active-local");
    }
    let inst = setup(s);
    var nested: i64 = -1;
    if mode == "nested" { nested = load(eng,s,"p038/explicit-return"); }
    let made = call(eng,s,inst,"make",[wtype::val_i32(73)]);
    let obj = value(s,made);
    wrt::release_published(s,[obj]);
    if mode == "cancel" {
        var other = wrt::Store {};
        let other_inst = setup(other);
        let second = call(eng,other,other_inst,"make",[wtype::val_i32(73)]);
        let other_obj = value(other,second);
        wrt::release_published(other,[other_obj]);
        assert(call(eng,other,other_inst,"run",[obj]).err.kind == wtype::ErrorKind.Host);
        wrt::store_cancel(s);
        resource(call(eng,s,inst,"run",[obj]),"execution cancelled");
        wrt::store_reset_cancellation(s);
        let stats,e = wrt::store_collect(s);
        expect(e);
        assert(stats.reclaimed == 1);
        assert(call(eng,s,inst,"run",[obj]).err.kind == wtype::ErrorKind.Host);
        collect(other,0);
        return;
    }
    let f,e = wrt::store_export_func(s,inst,"run");
    expect(e);
    var calls: i64 = 0;
    let out = wrt::invoke_handle_with_outcome(eng,s,f,[obj]) { kind,id =>
        assert(kind == 3 && id == 4);
        collect(s,1);
        if nested >= 0 {
            let number = call(eng,s,nested,"run",EMPTY);
            assert(value(s,number) == wtype::val_i32(42));
            collect(s,1);
        }
        calls += 1;
        wrt::RunOutcome {}
    };
    if fuel >= 0 && fuel < 10 { resource(out,"fuel exhausted"); }
    else { assert(value(s,out) == wtype::val_i32(73)); }
    assert(calls == (if fuel < 0 || fuel >= 7 { 1 } else { 0 }));
    let stats,ec = wrt::store_collect(s);
    expect(ec);
    assert(stats.live == 0 && stats.reclaimed == 1 && s.gc_bytes == 0);
}

// p117 checks the entire memory image even when execution runs out of
// fuel immediately after a store or an exception crosses a frame.
fn exceptions(name: const u8[:], fuel: i64, threshold: i64, expected: i32) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(fuel)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p117/eh");
    let out = call(eng,s,inst,name,[wtype::val_i32(9)]);
    if fuel < threshold { resource(out,"fuel exhausted"); }
    else if name == "caught" { assert(value(s,out) == wtype::val_i32(expected)); }
    else {
        assert(out.kind == wrt::OutcomeKind.Exception);
        let actual,e = wrt::store_exception_tag(s,out.exception);
        expect(e);
        assert(actual == tag(s,inst,"failure"));
        var payload: wtype::Value[>..] = [];
        expect(wrt::store_exception_payload(s,out.exception,payload));
        assert(payload.len == 1 && payload[0] == wtype::val_i32(expected));
        wrt::release_published(s,[wtype::val_ref(out.exception)]);
        let _,ec = wrt::store_collect(s);
        expect(ec);
        let _,stale = wrt::store_exception_tag(s,out.exception);
        assert(!wtype::err_is_ok(stale));
    }
    if name == "nested_uncaught" {
        wrt::store_cancel(s);
        resource(call(eng,s,inst,name,[wtype::val_i32(9)]),"execution cancelled");
        wrt::store_reset_cancellation(s);
        collect(s,0);
        assert(s.gc_bytes == 0);
    }
    let mem,em = wrt::store_export_handle(s,inst,"memory");
    expect(em);
    var image: u8[>..] = [];
    expect(wrt::store_read_memory(s,mem,0,65536,image));
    assert(image.len == 65536);
    for b,j in image {
        if j == 0 && name == "caught" && fuel >= 8 { assert(b == 10); }
        else { assert(b == 0); }
    }
}

fn pair(s: const wrt::Store&, out: wrt::RunOutcome, first: i32, second: i64) {
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == 2);
    assert(s.last_results[out.results_start] == wtype::val_i32(first));
    assert(s.last_results[out.results_start+1] == wtype::val_i64(second));
}

fn branch_values() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(-1)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let overlap = load(eng,s,"branch/overlap_multivalue");
    let both = call(eng,s,overlap,"pair",EMPTY);
    pair(s,both,7,9);
    let zero = call(eng,s,overlap,"zero",EMPTY);
    assert(value(s,zero) == wtype::val_i32(11));
    let loops = load(eng,s,"branch/loop_params_br_table");
    let path = tag(s,loops,"path");
    let nested = load(eng,s,"branch/nested_catch_order");
    for j in 2 {
        let n: i32 = if j == 0 { 0 } else { 17 };
        let args = call(eng,s,loops,"loop_params",[wtype::val_i32(n)]);
        pair(s,args,0,n);
        let table = call(eng,s,loops,"table",[wtype::val_i32(if j == 0 { 0 } else { 2 })]);
        pair(s,table,7,70);
        let flag,e = wrt::store_get_global(s,path);
        expect(e);
        assert(flag == wtype::val_i32(if j == 0 { 1 } else { 0 }));
        let caught = call(eng,s,nested,"run",[wtype::val_i32(j as i32)]);
        assert(value(s,caught) == wtype::val_i32(if j == 0 { 1105 } else { 1117 }));
    }
    let plain = load(eng,s,"branch/try_table_normal");
    wrt::reset_performance_counters(s);
    let sum = call(eng,s,plain,"run",[wtype::val_i32(32)]);
    let counters = wrt::performance_counters(s);
    assert(counters.branch_result_allocations > 0 && counters.instruction_clone_bytes > 0);
    assert(counters.source_dispatches == counters.instruction_clone_events);
    assert(value(s,sum) == wtype::val_i32(496));
}

// p024 catch lists stay in the module, so only the number of live labels
// affects the charge. p022 also resolves the yield tag across two modules.
fn captured_handlers(name: const u8[:], sample: i64, external: bool = false) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(-1)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    if external {
        let provider = load(eng,s,"bench_wasm/integration/cross_module_provider");
        let h = tag(s,provider,"yield");
        wrt::store_define_link(s,"provider","yield",wrt::ExternVal {kind: h.kind,addr: h.addr});
    }
    let inst = load(eng,s,name);
    wrt::reset_performance_counters(s);
    let suspended = call(eng,s,inst,"run",EMPTY);
    assert(wrt::performance_counters(s).source_dispatches > 0);
    expect(suspended.err);
    assert(suspended.kind == wrt::OutcomeKind.Suspended);
    if external { assert(suspended.results_len == 0); }
    else {
        assert(suspended.results_len == 1);
        assert(s.last_results[suspended.results_start] == wtype::val_i32(7));
    }
    let v = wtype::val_ref(suspended.continuation);
    var root = keep(s,v);
    collect(s,1);
    check_bytes(s,charge(sample));
    let resumed = call(eng,s,inst,"resume",[v]);
    assert(value(s,resumed) == wtype::val_i32(if external { 77 } else { 29 }));
    collect(s,1);
    check_bytes(s,charge(sample+1));
    let stale = call(eng,s,inst,"resume",[v]);
    assert(stale.err.kind == wtype::ErrorKind.Trap);
    cleanup(s,root);
}

// p120 switches from a bound continuation to a worker, which resumes
// the outgoing frame. Its local 7 must survive the round trip.
fn switching(fuel: i64, depth: i64, limited: bool) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = configure(fuel);
    cfg.limits.max_call_depth = depth;
    if limited { cfg.limits.max_continuation_bytes = charge(27); }
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p120/switch");
    let out = call(eng,s,inst,"run",EMPTY);
    if fuel >= 0 && fuel < 18 { resource(out,"fuel exhausted"); }
    else if depth == 2 { resource(out,"continuation frame budget"); }
    else if limited { resource(out,"continuation byte budget"); }
    else {
        assert(value(s,out) == wtype::val_i32(9));
        check_bytes(s,charge(27));
    }
    collect(s,0);
    check_bytes(s,0);
    assert(s.gc_bytes == 0);
}

fn image(s: const wrt::Store&, inst: i64, first: u8) {
    let mem = tag(s,inst,"memory");
    var bytes: u8[>..] = [];
    expect(wrt::store_read_memory(s,mem,0,65536,bytes));
    assert(bytes.len == 65536 && bytes[0] == first);
    for b in bytes[1..] { assert(b == 0); }
}

fn rejected_resumes() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = configure(-1);
    cfg.limits.max_call_depth = 16;
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    var other = wrt::Store {};
    wrt::store_init(s,eng);
    wrt::store_init(other,eng);
    let name = "bench_wasm/integration_p113/integration_cont_prefix";
    let inst = load(eng,s,name);
    let second = load(eng,other,name);
    let out = call(eng,s,inst,"run",[wtype::val_i32(32)]);
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Suspended && out.results_len == 1);
    assert(s.last_results[out.results_start] == wtype::val_i32(64));
    let v = wtype::val_ref(out.continuation);
    var root = keep(s,v);
    let inputs: wtype::Value[2] = [v,wtype::val_i32(7)];
    assert(call(eng,other,second,"resume",inputs).err.kind == wtype::ErrorKind.Host);
    wrt::store_cancel(s);
    resource(call(eng,s,inst,"resume",inputs),"execution cancelled");
    wrt::store_reset_cancellation(s);
    image(s,inst,0);
    let resumed = call(eng,s,inst,"resume",inputs);
    assert(value(s,resumed) == wtype::val_i32(7));
    image(s,inst,7);
    image(other,second,0);
    assert(call(eng,s,inst,"resume",inputs).err.kind == wtype::ErrorKind.Trap);
    cleanup(s,root);
    assert(call(eng,s,inst,"resume",inputs).err.kind == wtype::ErrorKind.Host);
}

// p065 uses identical declarations in a tag provider and consumer.
// The consumer either accepts subtypes or requires an exact struct.
fn numeric_instance(eng: wrt::Engine&, s: wrt::Store&, exact: bool) -> i64,wrt::HostHandle {
    let source = load(eng,s,if exact { "p065/exact_provider" } else { "p065/provider" });
    let t = tag(s,source,"yield");
    wrt::store_define_link(s,"provider","yield",wrt::ExternVal {kind: t.kind,addr: t.addr});
    let inst = load(eng,s,if exact { "p065/exact_capture" } else { "p065/numeric_capture" });
    return inst,t;
}

fn numeric_view(s: const wrt::Store&, pc: i64, fuel: u64) {
    var d = wrt::DiagnosticSnapshot {};
    assert(wrt::execution_snapshot(s,d) && !d.truncated && d.pending_boundary_charged);
    assert(d.cursor.source_pc == pc && d.has_fuel && d.remaining_fuel == fuel);
    let frame = d.frames[d.frames.len-1];
    assert(frame.local_count == 1 && d.locals[frame.locals_start].lo == 13);
    assert(d.operand_count >= 1 && d.operands[0].lo == 99);
}

fn numeric_capture(exact: bool, mode: const u8[:], fuel: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    let index: i64 = if exact { 30 } else { 28 };
    var cfg = configure(fuel);
    cfg.limits.max_call_depth = if mode == "depth" { 1 } else { 16 };
    if mode == "short" { cfg.limits.max_continuation_bytes = charge(index)-1; }
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,t = numeric_instance(eng,s,exact);
    // p134 repeats the same suspension on three consecutive entries.
    let repeats: i64 = if fuel == 100 { 3 } else { 1 };
    for _ in repeats { numeric_round(eng,s,inst,t,index,mode,fuel,exact); }
}

fn numeric_round(eng: wrt::Engine&, s: wrt::Store&, inst: i64, t: wrt::HostHandle, index: i64,
    mode: const u8[:], fuel: i64, exact: bool) {
    fn run(name: const u8[:], values: const wtype::Value[:]) -> wrt::RunOutcome {
        call(eng,s,inst,name,values)
    }
    if fuel == 100 { request(eng,s,inst,"run",5); }
    let out = run("run",EMPTY);
    if mode == "short" || (fuel >= 0 && fuel < 6) {
        resource(out,if mode == "short" { "continuation byte budget" } else { "fuel exhausted" });
        collect(s,0);
        check_bytes(s,0);
        return;
    }
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Suspended && out.tag == t && out.results_len == 0);
    if fuel == 100 { numeric_view(s,5,94); }
    check_bytes(s,charge(index));
    let v = wtype::val_ref(out.continuation);
    var root = keep(s,v);
    collect(s,1);
    let made = run("make",EMPTY);
    let obj = value(s,made);
    let args: wtype::Value[2] = [v,obj];
    if mode == "depth" {
        for _ in 2 {
            resource(run("resume",args),"continuation frame budget");
            check_bytes(s,charge(index));
        }
    } else {
        if mode == "reject" {
            let mismatch = run("make_wrong",EMPTY);
            let wrong = value(s,mismatch);
            assert(run("resume",[v,wrong]).err.kind == wtype::ErrorKind.Host);
            check_bytes(s,charge(index));
            var other = wrt::Store {};
            wrt::store_init(other,eng);
            let dst,_ = numeric_instance(eng,other,exact);
            assert(call(eng,other,dst,"resume",args).err.kind == wtype::ErrorKind.Host);
            wrt::store_cancel(s);
            resource(run("resume",args),"execution cancelled");
            wrt::store_reset_cancellation(s);
            check_bytes(s,charge(index));
            wrt::release_published(s,[wrong]);
        }
        if fuel == 100 { request(eng,s,inst,"run",6); }
        let resumed = run("resume",args);
        if fuel >= 0 && fuel < 11 { resource(resumed,"fuel exhausted"); }
        else {
            assert(value(s,resumed) == wtype::val_i32(112));
            check_bytes(s,charge(index+1));
            if fuel == 100 { numeric_view(s,6,93); }
            let got = run("get",[obj]);
            assert(value(s,got) == wtype::val_i32(77));
        }
        assert(run("resume",args).err.kind == wtype::ErrorKind.Trap);
    }
    wrt::release_published(s,[obj]);
    cleanup(s,root);
}

fn numeric_exception(fuel: i64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(fuel)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p065/numeric_exception");
    if fuel >= 0 {
        let out = call(eng,s,inst,"run",EMPTY);
        if fuel < 8 { resource(out,"fuel exhausted"); }
        else { assert(value(s,out) == wtype::val_i32(20)); }
    } else {
        request(eng,s,inst,"thrower",3);
        let thrown = call(eng,s,inst,"thrower",EMPTY);
        assert(thrown.kind == wrt::OutcomeKind.Exception);
        let t,e = wrt::store_exception_tag(s,thrown.exception);
        expect(e);
        assert(t == tag(s,inst,"e"));
        var payload: wtype::Value[>..] = [];
        expect(wrt::store_exception_payload(s,thrown.exception,payload));
        assert(payload.len == 1 && payload[0] == wtype::val_i32(20));
        var d = wrt::DiagnosticSnapshot {};
        assert(wrt::execution_snapshot(s,d) && d.cursor.source_pc == 3);
        assert(d.operand_count == 1 && d.operands[0].lo == 20);
        wrt::release_published(s,[wtype::val_ref(thrown.exception)]);
    }
    collect(s,0);
}

fn numeric_barriers() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,configure(-1)));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"p065/barrier_guards");
    let names: const u8[:][4] = ["ref_local","vector_local","numeric_gc","numeric_ref"];
    for name,j in names {
        if j >= 2 { request(eng,s,inst,name,j-1); }
        let out = call(eng,s,inst,name,EMPTY);
        assert(value(s,out) == wtype::val_i32(42));
        if j >= 2 {
            var d = wrt::DiagnosticSnapshot {};
            assert(wrt::execution_snapshot(s,d) && d.cursor.source_pc == j-1);
            if j == 2 { assert(d.operand_count == 1 && d.operands[0].lo == 13); }
            else { assert(d.operand_count == 0); }
        }
        collect(s,0);
    }
}

// The only live reference is in the caller's local while the host
// collects, grows the instance list and invokes another guest.
fn numeric_reentry() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = configure(-1);
    cfg.limits.max_call_depth = 32;
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var path: u8[>..] = [];
    format(path,args()[1],"/p041/direct-numeric.wasm");
    var bytes: u8[>..] = [];
    assert(read_file(path,bytes));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    let inner,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let nested,en = wrt::store_export_func(s,inner,"zero_run");
    expect(en);
    let types: wtype::ValType[1] = [wtype::vt_i32()];
    expect(wrt::store_add_host_func(eng,s,"env","host",5,6,types,types));
    let outer = load(eng,s,"p041/host-gc-reentry");
    let f,ef = wrt::store_export_func(s,outer,"run");
    expect(ef);
    var calls: i64 = 0;
    let out = wrt::invoke_handle_with_outcome(eng,s,f,EMPTY) { k,id =>
        assert(k == 5 && id == 6);
        calls += 1;
        let arg = s.stack.pop();
        assert(arg == wtype::val_i32(5));
        let stats,e = wrt::store_collect(s);
        expect(e);
        assert(stats.live == 1 && stats.reclaimed == 0);
        for _ in 17 {
            let _,err = wrt::instantiate_module(eng,s,m);
            expect(err);
        }
        let result = wrt::invoke_handle(eng,s,nested,EMPTY);
        assert(value(s,result) == wtype::val_i32(29));
        s.stack.push(wtype::val_i32(6));
        wrt::stack_result(wtype::err_ok())
    };
    assert(calls == 1 && value(s,out) == wtype::val_i32(91));
    let stats,e = wrt::store_collect(s);
    expect(e);
    assert(stats.live == 0 && stats.reclaimed == 1);
}

fn main() {
    numeric_reentry();
    for j in 2 {
        let exact = j == 1;
        for fuel in 13 { numeric_capture(exact,"plain",fuel); }
        numeric_capture(exact,"plain",100);
        numeric_capture(exact,"short",-1);
        numeric_capture(exact,"depth",-1);
        numeric_capture(exact,"reject",-1);
    }
    for fuel in -1..13 { numeric_exception(fuel); }
    numeric_barriers();
    print("p065 continuation locals and operands, exact types and exception payloads passed");
    for fuel in 20 { switching(fuel,3,false); }
    switching(-1,2,false);
    switching(-1,3,true);
    switching(9,3,true);
    rejected_resumes();
    print("p120 switch fuel, frame and byte limits and rejected resumes passed");
    branch_values();
    captured_handlers("branch/captured_try_table_one",15);
    captured_handlers("branch/captured_try_table_four",17);
    captured_handlers("branch/try_table_depth_1",19);
    captured_handlers("branch/try_table_depth_4",21);
    captured_handlers("branch/try_table_depth_5",23);
    captured_handlers("bench_wasm/integration/cross_module_consumer",25,true);
    print("p022 and p024 cross-module capture, branch values and catch order passed");
    active_local("plain",-1);
    active_local("nested",-1);
    active_local("cancel",-1);
    for fuel in 3..11 { active_local("plain",fuel); }
    for fuel in 15 { exceptions("caught",fuel,12,10); }
    for fuel in 7 { exceptions("uncaught",fuel,4,11); }
    for fuel in 9 { exceptions("nested_uncaught",fuel,6,12); }
    print("p116 and p117 active locals and exception transfers passed");
    for fuel in -1..9 { cross("plain",fuel); }
    cross("bind",-1);
    for fuel in -1..10 { throwing("plain",fuel); }
    for fuel in 18 { throwing("caught",fuel); }
    for fuel in 5..11 { throwing("unhandled",fuel); }
    throwing("foreign",-1);
    throwing("local",8);
    cross("limited",-1);
    cross("short",-1);
    install_limit(2);
    install_limit(3);
    fresh(false);
    fresh(true);
    print("p118 and p119 continuation cases passed");
}
