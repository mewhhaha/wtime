import std;
import os;
import types.error;
import types.features;
import types.types;
import types.parallel_io;
import decode.module;
import runtime.engine;
import runtime.store;
import runtime.exec;
import runtime.links;
import runtime.linker;
import runtime.invoke;
import runtime.inspect;
import runtime.host;
import runtime.plan;
import runtime.module_workers;
import runtime.view_io;

fn require(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn worker(eng: wrt::Engine&, m: wrt::ModuleHandle, lane: i64, tag: i64) -> i64 {
    if tag == -1 && lane == 1 { return -1; }
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var links = wrt::Linker {};
    wrt::linker_init(links,eng);
    assert(eng.module_pool_id != m.pool && s.limits.max_call_depth == 137);
    let inst,ei = wrt::linker_instantiate(links,eng,s,m);
    require(ei);
    var count: i64 = 0;
    let ee = wrt::store_instance_exports(s,inst) { name,h =>
        let _ = name;
        let _ = h;
        count += 1;
    };
    require(ee);
    let size,es = wrt::module_source_bytes(eng,m);
    require(es);
    if size == 8 {
        assert(count == 0);
    } else {
        assert(count > 0 && wrt::function_plan_index(eng,m,0) >= 0);
        let f,ef = wrt::store_export_func(s,inst,"run");
        require(ef);
        let h,eh = wrt::store_export_handle(s,inst,"memory");
        require(eh);
        assert(tag > 0 && s.limits.has_fuel && s.limits.fuel == 100);
        let input: i32 = if lane == 0 { 21 } else { 37 };
        let _ = wrt::view_atomic(tag,0,8,2,1,0);
        let deadline = clock_ns()+5000000000;
        while wrt::view_atomic(tag,0,8,0,0,0) < 2 { assert(clock_ns() < deadline); }
        for _ in 20 {
            let out = wrt::invoke_handle(eng,s,f,[wtype::val_i32(input)]);
            assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1);
            assert(s.last_results[out.results_start].lo == 3*((input as u64)+1));
            var bytes: u8[>..] = [];
            require(wrt::store_read_memory(s,h,8,4,bytes));
            assert(bytes[0] == input && bytes[1] == 0 && bytes[2] == 0 && bytes[3] == 0);
        }
        assert(eng.lowered.len > 0);
    }
    // A worker-local append cannot enlarge the parent's handle range.
    let local,ec = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0]);
    require(ec);
    assert(local.pool != m.pool && wrt::module_handle_valid(eng,local));
    assert(!wrt::module_handle_valid(eng,wrt::ModuleHandle {m.pool,local.index}));
    let _,bad = wrt::linker_instantiate(links,eng,s,wrt::ModuleHandle {m.pool,m.index+1});
    assert(bad.kind == wtype::ErrorKind.Link);
    return wtype::map_control(15,0,0,0);
}

fn both(eng: wrt::Engine&, m: wrt::ModuleHandle, tag: i64 = 0) {
    let tid = wtype::map_control(15,0,0,0);
    let before = eng.modules.len;
    var tids: i64[>..] = [];
    require(wrt::run_module_workers(eng,m,2,tids,tag));
    assert(tids.len == 2 && tids[0] > 0 && tids[1] > 0 && tids[0] != tids[1]);
    assert(tids[0] != tid && tids[1] != tid && eng.modules.len == before);
}

fn main() {
    if wrt::dispatch_module_worker(worker) { return; }
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool:pool,..};
    var cfg = wtype::config_default();
    cfg.limits.max_call_depth = 137;
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = 100;
    require(wrt::engine_init(eng,cfg));
    let bytes: u8[8] = [0,97,115,109,1,0,0,0];
    let a,ea = wrt::engine_compile_module(eng,bytes);
    require(ea);
    let b,eb = wrt::engine_compile_module(eng,bytes);
    require(eb);
    let na,esa = wrt::module_source_bytes(eng,a);
    let nb,esb = wrt::module_source_bytes(eng,b);
    require(esa);
    require(esb);
    assert(na == 8 && na == nb);
    var partial: i64[>..] = [];
    let failed = wrt::run_module_workers(eng,a,2,partial,-1);
    assert(failed.kind == wtype::ErrorKind.Host && partial.len == 0);
    both(eng,a);

    var other_pool = wdec::Module {};
    var other = wrt::Engine {pool:other_pool,..};
    require(wrt::engine_init(other,cfg));
    let _,eo = wrt::engine_compile_module(other,bytes);
    require(eo);
    var s = wrt::Store {};
    wrt::store_init(s,other);
    var l = wrt::Linker {};
    wrt::linker_init(l,other);
    let _,foreign = wrt::linker_instantiate(l,other,s,a);
    assert(foreign.kind == wtype::ErrorKind.Link);
    var results: i64[>..] = [];
    let denied = wrt::run_module_workers(other,a,2,results);
    assert(denied.kind == wtype::ErrorKind.Link && results.len == 0);
    print("T035 duplicate source size, two module workers, empty exports and foreign rejection");

    var input: u8[>..] = [];
    assert(read_file(args()[1],input));
    let _,ep = wrt::engine_compile_module(eng,input);
    require(ep);
    let direct,ed = wrt::engine_compile_module(eng,input);
    require(ed);
    assert(wrt::prepare_function_plans(eng,direct));
    input.clear();
    let barrier = wrt::view_io(0,0,8,0);
    assert(barrier > 0);
    both(eng,direct,barrier);
    assert(wrt::view_io(8,barrier,0,0) == 0);
    assert(eng.lowered.len == 0);
    var first = wrt::Store {};
    wrt::store_init(first,eng);
    let inst,ei = wrt::instantiate_module(eng,first,direct);
    require(ei);
    let f,ef = wrt::store_export_func(first,inst,"run");
    require(ef);
    let out = wrt::invoke_handle(other,s,f,[wtype::val_i32(21)]);
    assert(out.kind == wrt::OutcomeKind.Error);
    print("P134 two native workers, 40 direct calls with isolated memory and foreign Store rejection");
}
