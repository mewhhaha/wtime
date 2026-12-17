import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.inspect;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn control(eng: const wrt::Engine&, m: wrt::ModuleHandle) -> i64 {
    let a,e = wrt::module_lowered_control_bytes(eng,m);
    expect(e);
    return a;
}

fn group(fuel: bool) {
    var cfg = wtype::config_default();
    cfg.limits.has_fuel = fuel;
    cfg.limits.fuel = 64;
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    let argv = args();
    let _,bad = wrt::module_function_plan_bytes(eng,wrt::ModuleHandle {});
    assert(bad.kind == wtype::ErrorKind.Host);
    var retained: i64 = 0;
    for index in 0..argv.len-1 {
        if index == 0 && !fuel { continue; }
        var bytes: u8[>..] = [];
        assert(read_file(argv[index+1],bytes));
        let m,ec = wrt::engine_compile_module(eng,bytes);
        expect(ec);
        let copy = m;
        assert(control(eng,copy) == 0);
        let before,eb = wrt::module_function_plan_bytes(eng,m);
        expect(eb);
        // Check the actual bounds on the constant function and nested loop.
        let body = eng.pool.bodies[eng.modules[m.index].bodies_start];
        if index == 1 { assert(body.stack_peak == 1 && body.maximum_nesting == 1); }
        if index == 5 { assert(body.stack_peak == 0 && body.maximum_nesting == 3); }
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let i,ei = wrt::instantiate_module(eng,s,m);
        expect(ei);
        let f,found = wrt::store_instance_export(s,i,"f");
        assert(found);
        let size,es = wrt::module_source_bytes(eng,m);
        expect(es);
        var line: u8[>..] = [];
        format(line,index," ",size," ",control(eng,m));
        for _ in 2 {
            let empty: wtype::Value[0] = [];
            let r = wrt::invoke_func(eng,s,f.addr,empty);
            if index == 0 { assert(r.err.kind == wtype::ErrorKind.ResourceLimit); }
            else { assert(r.kind == wrt::OutcomeKind.Returned); }
            assert(control(eng,m) == control(eng,copy));
            format(line," ",control(eng,copy));
        }
        let plan,ep = wrt::module_function_plan_bytes(eng,copy);
        expect(ep);
        assert(before == plan);
        retained += control(eng,copy);
        assert(eng.controls.len*8 == retained);
        print(line," ",plan);
    }
}

fn main() {
    group(true);
    group(false);
}
