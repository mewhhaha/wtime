// Observable results and complete post-call memory images for Rust p066.
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.host;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn report(s: const wrt::Store&, mem: wrt::HostHandle, result: wrt::RunOutcome) {
    if result.kind == wrt::OutcomeKind.Error {
        print(result.err.kind," ",result.err.msg);
    } else {
        assert(result.kind == wrt::OutcomeKind.Returned);
        if result.results_len == 0 { print("ok"); }
        else {
            assert(result.results_len == 1);
            let v = s.last_results[result.results_start];
            assert(v.kind == wtype::ValKind.I32);
            print("i32 ",wtype::val_as_i32(v));
        }
    }
    var page: u8[>..] = [];
    expect(wrt::store_read_memory(s,mem,0,65536,page));
    assert(page.len == 65536);
    write_stdout(page);
}

fn sample(eng: wrt::Engine&, m: wrt::ModuleHandle, n: i32, prefix: bool, errors: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,e = wrt::instantiate_module(eng,s,m);
    expect(e);
    let prepare,ep = wrt::store_export_func(s,inst,"prepare");
    expect(ep);
    let run,er = wrt::store_export_func(s,inst,"run");
    expect(er);
    let mem,em = wrt::store_export_handle(s,inst,"memory");
    expect(em);
    let inputs: wtype::Value[1] = [wtype::val_i32(n)];
    if prefix {
        var seed: u8[>..] = [];
        seed.resize(65536,0x5a);
        expect(wrt::store_write_memory(s,mem,0,seed));
    }
    let prepared = wrt::invoke_handle(eng,s,prepare,inputs);
    if prefix { report(s,mem,prepared); return; }
    expect(prepared.err);
    if errors {
        report(s,mem,prepared);
        let empty: wtype::Value[0] = [];
        let invalid = wrt::invoke_handle(eng,s,run,empty);
        report(s,mem,invalid);
        wrt::store_cancel(s);
    }
    let result = wrt::invoke_handle(eng,s,run,inputs);
    report(s,mem,result);
}

fn workload(bytes: const u8[:], sizes: const i32[:], fuel: i64) {
    var cfg = wtype::config_default();
    cfg.features = wtype::features_mvp();
    if fuel >= 0 { cfg.limits.has_fuel = true; cfg.limits.fuel = fuel as u64; }
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    let m,e = wrt::engine_compile_module(eng,bytes);
    expect(e);
    if fuel >= 0 { sample(eng,m,sizes[0],true,false); return; }
    for n in sizes {
        for _ in 5 { sample(eng,m,n,false,false); }
    }
    sample(eng,m,sizes[0],false,true);
}

fn main() {
    var bytes: u8[>..] = [];
    assert(read_file(args()[1],bytes));
    var sizes: i32[>..] = [];
    for arg in args()[2..] {
        let n,ok = parse_int(arg);
        assert(ok);
        sizes.push(n as i32);
    }
    for fuel in -1..129 { workload(bytes,sizes,fuel); }
}
