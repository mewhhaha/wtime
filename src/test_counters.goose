import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn group(fuel: u64) {
    var cfg = wtype::config_default();
    cfg.limits.has_fuel = fuel != 0;
    cfg.limits.fuel = fuel;
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    var host = wrt::Store {};
    wrt::store_init(host,eng);
    let params = [wtype::vt_i32()];
    let id,eh = wrt::store_create_host_func(eng,host,1,1,params,params);
    expect(eh);
    wrt::reset_performance_counters(host);
    let result = wrt::invoke_func_with_host(eng,host,id,[wtype::val_i32(42)]) { kind,slot =>
        assert(kind == 1 && slot == 1);
        wtype::err_ok()
    };
    expect(result.err);
    let count = wrt::performance_counters(host);
    assert(count.root_snapshot_allocations == 1 && count.frame_entries == 0 && count.source_dispatches == 0);
    let argv = args();
    for index in 1..argv.len {
        var bytes: u8[>..] = [];
        assert(read_file(argv[index],bytes));
        let m,ec = wrt::engine_compile_module(eng,bytes);
        expect(ec);
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let i,ei = wrt::instantiate_module(eng,s,m);
        expect(ei);
        let f,found = wrt::store_instance_export(s,i,"run");
        assert(found);
        wrt::clear_opcode_coverage(s);
        for a in 2 {
            let r = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(a as i32)]);
            var line: u8[>..] = [];
            if r.kind == wrt::OutcomeKind.Returned {
                assert(r.results_len == 1);
                format(line,wtype::val_as_i32(s.last_results[r.results_start]));
            } else {
                assert(r.kind == wrt::OutcomeKind.Error);
                line.append(wtype::error_kind_name(r.err.kind));
            }
            line.push(' ');
            wrt::counter_snapshot_json(wrt::performance_counters(s),line);
            print(line);
        }
        let saved = wrt::performance_counters(s);
        var keys: u16[>..] = [];
        wrt::opcode_coverage(s, keys);
        assert(keys.len > 0);
        let distinct = keys.len;
        for j in 1..distinct { assert(keys[j - 1] < keys[j]); }
        wrt::reset_performance_counters(s);
        wrt::opcode_coverage(s, keys);
        assert(keys.len == distinct);
        wrt::clear_opcode_coverage(s);
        wrt::opcode_coverage(s, keys);
        assert(keys.len == 0);
        assert(wrt::performance_counters(s) == wrt::CounterSnapshot {});
        assert(saved.source_dispatches > 0);
        wrt::disable_performance_counters(s);
        let _ = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(0)]);
        wrt::opcode_coverage(s, keys);
        assert(keys.len == 0);
        assert(wrt::performance_counters(s) == wrt::CounterSnapshot {});
    }
}

fn main() {
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::reset_performance_counters(a);
    wrt::reset_performance_counters(b);
    wrt::counter_add(a.counter_storage[0].source_dispatches,0xffffffffffffffff);
    wrt::counter_add(a.counter_storage[0].source_dispatches,1);
    assert(wrt::performance_counters(a).source_dispatches == 0xffffffffffffffff);
    assert(wrt::performance_counters(b) == wrt::CounterSnapshot {});
    wrt::reset_performance_counters(a);
    assert(wrt::performance_counters(a) == wrt::CounterSnapshot {});
    group(0);
    group(2);
    group(64);
}
