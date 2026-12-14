// Replays the binaries and budgets from proposals.rs and register_parity_regressions.rs.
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
import runtime.gc;

let EMPTY: wtype::Value[0] = [];
let NONE: wtype::ValType[0] = [];

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn read(name: const u8[:], out: u8[>..]&) {
    var path: u8[>..] = [];
    format(path,args()[1],"/",name);
    assert(read_file(path,out));
}

fn compile(eng: wrt::Engine&, name: const u8[:]) -> wrt::ModuleHandle {
    var bytes: u8[>..] = [];
    read(name,bytes);
    let m,e = wrt::engine_compile_module(eng,bytes);
    expect(e);
    return m;
}

fn instance(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle) -> i64 {
    let inst,e = wrt::instantiate_module(eng,s,m);
    expect(e);
    return inst;
}

fn func(s: const wrt::Store&, inst: i64, name: const u8[:]) -> wrt::FuncHandle {
    let f,e = wrt::store_export_func(s,inst,name);
    expect(e);
    return f;
}

fn item(s: const wrt::Store&, inst: i64, name: const u8[:]) -> wrt::HostHandle {
    let h,e = wrt::store_export_handle(s,inst,name);
    expect(e);
    return h;
}

fn returned(s: const wrt::Store&, out: wrt::RunOutcome, expected: const wtype::Value[:]) {
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == expected.len);
    for j in expected.len { assert(s.last_results[out.results_start+j] == expected[j]); }
}

fn i(n: i32) -> wtype::Value { wtype::val_i32(n) }
fn l(n: i64) -> wtype::Value { wtype::val_i64(n) }

fn proposal(test: const u8[:], j: i64) {
    var cfg = wtype::config_default();
    if test == "arrays" {
        var buf: u8[>..] = [];
        read("budget",buf);
        let budget,ok = parse_int(buf);
        assert(ok && budget > 0);
        cfg.limits.max_gc_bytes = budget;
        if j == 2 { cfg.limits.max_gc_bytes += 256; }
    } else if test == "large" {
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = 50000;
    } else if test == "worker" {
        cfg = wtype::config_untrusted_worker();
        cfg.limits.fuel = 1000;
    }
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var m = wrt::ModuleHandle {};
    if test == "worker" {
        var shared: u8[>..] = [];
        read("fixtures/feature_profiles/threads.wasm",shared);
        let _,err = wrt::engine_compile_module(eng,shared);
        assert(err.kind == wtype::ErrorKind.DisabledFeature);
        m = compile(eng,"spin.wasm");
    } else if test == "large" { m = compile(eng,"large.wasm"); }
    else if test == "arrays" { m = compile(eng,"arrays.wasm"); }
    else if test == "wide" { m = compile(eng,"fixtures/wide.wasm"); }
    else { m = compile(eng,"fixtures/memory-proposals.wasm"); }
    let inst = instance(eng,s,m);
    fn call(name: const u8[:], inputs: const wtype::Value[:]) -> wrt::RunOutcome {
        let f = func(s,inst,name);
        return wrt::invoke_handle(eng,s,f,inputs);
    }
    fn check(name: const u8[:], inputs: const wtype::Value[:], results: const wtype::Value[:]) {
        let out = call(name,inputs);
        returned(s,out,results);
    }
    fn check_bytes(expected: const u8[:]) {
        let memory = item(s,inst,"bytes");
        var buf: u8[>..] = [];
        expect(wrt::store_read_memory(s,memory,0,expected.len as u64,buf));
        assert(buf == expected);
    }
    if test == "pages" {
        check("byte-size",EMPTY,[i(4)]);
        check("byte-grow",[i(3)],[i(4)]);
        check("byte-size",EMPTY,[i(7)]);
        check("byte-grow",[i(10)],[i(-1)]);
        check_bytes([0,0,0,0,0,0,0]);
    } else if test == "memory64" {
        check("wide-size",EMPTY,[l(1)]);
        check("write-read",[l(3),l(-7)],[l(-7)]);
        assert(call("write-read",[l(-1),l(0)]).err.kind == wtype::ErrorKind.Trap);
        check("wide-grow",[l(1)],[l(1)]);
        check("wide-grow",[l(0x7fffffffffffffff)],[l(-1)]);
    } else if test == "copy" {
        check("write-read",[l(0),l(0x01020304)],[l(0x01020304)]);
        check("copy",[i(0),l(0),i(4)],EMPTY);
        check_bytes([4,3,2,1]);
        assert(call("copy",[i(1),l(0),i(4)]).err.kind == wtype::ErrorKind.Trap);
        check_bytes([4,3,2,1]);
    } else if test == "wide" {
        check("add",[l(-1),l(0),l(1),l(0)],[l(0),l(1)]);
        check("mul-u",[l(-1),l(-1)],[l(1),l(-2)]);
    } else if test == "arrays" {
        if j == 0 { check("init_data",EMPTY,[i(2080)]); }
        else if j == 1 { check("init_elem",EMPTY,[i(64)]); }
        else { check("copy_distinct",EMPTY,[i(528)]); }
    } else if test == "large" { check("loop",EMPTY,[i(2000)]); }
    else if test == "worker" {
        assert(call("spin",EMPTY).err.kind == wtype::ErrorKind.ResourceLimit);
    } else { exit(1); }
}

fn regression(test: const u8[:], variant: bool) {
    var cfg = wtype::config_all_phase3();
    if test == "labels" {
        cfg.limits.max_locals = 2;
        cfg.limits.max_total_locals = 2;
    } else if test == "tail" { cfg.limits.max_table_elements = 1; }
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    if test == "labels" {
        let m = compile(eng,"labels.wasm");
        let inst = instance(eng,s,m);
        let three = wrt::invoke_handle(eng,s,func(s,inst,"chain3"),EMPTY);
        assert(three.err.kind == wtype::ErrorKind.ResourceLimit && three.err.msg == "active control labels limit");
        let two = wrt::invoke_handle(eng,s,func(s,inst,"chain2"),EMPTY);
        returned(s,two,EMPTY);
    } else if test == "cancel" {
        let m = compile(eng,"cancel.wasm");
        let tag,et = wrt::store_create_tag(s,NONE,NONE);
        expect(et);
        let ex,ee = wrt::store_create_exception(eng,s,tag,EMPTY);
        expect(ee);
        expect(wrt::store_add_host_func(eng,s,"env","cancel_throw",0,0,NONE,NONE));
        let inst = instance(eng,s,m);
        let f = func(s,inst,if variant { "caught_tail_call" } else { "caught_call" });
        let out = wrt::invoke_handle_with_outcome(eng,s,f,EMPTY) { k,id =>
            assert(k == 0 && id == 0);
            wrt::store_cancel(s);
            wrt::RunOutcome {kind: wrt::OutcomeKind.Exception,exception: ex,..}
        };
        assert(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "execution cancelled");
    } else if test == "typed-null" {
        let a = compile(eng,"provider.wasm");
        let b = compile(eng,"consumer.wasm");
        var tag = wrt::HostHandle {};
        if variant {
            let t,e = wrt::store_create_module_tag(eng,s,a,2);
            expect(e);
            tag = t;
        } else {
            let ia = instance(eng,s,a);
            tag = item(s,ia,"t");
        }
        wrt::store_define_link(s,"env","t",wrt::ExternVal {kind: tag.kind,addr: tag.addr});
        let ib = instance(eng,s,b);
        let caught = wrt::invoke_handle(eng,s,func(s,ib,"catch_null"),EMPTY);
        returned(s,caught,[i(1)]);
        let thrown = wrt::invoke_handle(eng,s,func(s,ib,"throw_null"),EMPTY);
        assert(thrown.kind == wrt::OutcomeKind.Exception);
        let t,et = wrt::store_exception_tag(s,thrown.exception);
        expect(et);
        assert(t == tag);
        var payload: wtype::Value[>..] = [];
        expect(wrt::store_exception_payload(s,thrown.exception,payload));
        assert(payload.len == 1 && payload[0] == wtype::val_ref(wtype::ref_null(wtype::heap_defined(0))));
    } else if test == "tail" {
        let m = compile(eng,"tail.wasm");
        expect(wrt::store_add_host_func(eng,s,"env","collect_and_alloc",0,0,NONE,NONE));
        let f,ef = wrt::store_create_module_host_func(eng,s,m,2,0,1);
        expect(ef);
        wrt::store_define_link(s,"env","collect_read_arg",wrt::ExternVal {addr: f,..});
        expect(wrt::store_add_host_func(eng,s,"env","collect_only",0,2,NONE,NONE));
        let inst = instance(eng,s,m);
        let alloc = func(s,inst,"alloc_one");
        let getter = func(s,inst,"read_field");
        let names = ["tail_op_root","tail_loc_root","tail_keep_arg","outer_keep"];
        for j in 4 {
            let target = func(s,inst,names[j]);
            let out = wrt::invoke_handle_with_outcome(eng,s,target,EMPTY) { k,id =>
                assert(k == 0 && id <= 2);
                let stats,ec = wrt::store_collect(s);
                expect(ec);
                assert(stats.live == (if id == 0 { 0 } else { 1 }));
                var r = wrt::RunOutcome {};
                if id == 0 { r = wrt::invoke_handle(eng,s,alloc,EMPTY); }
                else if id == 1 {
                    let arg = s.stack[s.stack.len-1];
                    let failed = wrt::invoke_handle(eng,s,alloc,EMPTY);
                    assert(failed.err.kind == wtype::ErrorKind.ResourceLimit);
                    r = wrt::invoke_handle(eng,s,getter,[arg]);
                }
                r
            };
            if j < 2 { returned(s,out,EMPTY); }
            else { returned(s,out,[i(if j == 2 { 42 } else { 77 })]); }
            let _,ec = wrt::store_collect(s);
            expect(ec);
        }
    }
}

fn nested(test: const u8[:], cap: u64) {
    var cfg = wtype::config_default();
    if test == "blocks" {
        cfg.limits.max_call_depth = 64;
        cfg.limits.max_total_locals = 64000;
    } else if cap != 0 { cfg.limits.max_store_memory_bytes = cap; }
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var file: u8[>..] = [];
    format(file,test,".wasm");
    let m = compile(eng,file);
    let inst = instance(eng,s,m);
    if test == "countdown" {
        let out = wrt::invoke_handle(eng,s,func(s,inst,"tail"),[i(30)]);
        returned(s,out,[i(42)]);
    } else {
        let f = func(s,inst,if test == "rec" { "rec" } else { "run" });
        let out = wrt::invoke_handle(eng,s,f,EMPTY);
        if cap == 128 || cap == 64 { returned(s,out,EMPTY); }
        else if test == "branch" { returned(s,out,[i(25)]); }
        else {
            assert(out.err.kind == wtype::ErrorKind.ResourceLimit);
            if test == "slots" || test == "rec" { assert(out.err.msg == "active local slots limit"); }
            else if test != "catches" { assert(out.err.msg == "active control labels limit"); }
        }
    }
    assert(s.labels.len == 0 && s.frames.len == 0 && s.locals.len == 0);
}

fn main() {
    let test = args()[2];
    if test == "cancel" || test == "typed-null" {
        regression(test,false);
        regression(test,true);
    } else if test == "labels" || test == "tail" { regression(test,false); }
    else if test == "arrays" { for j in 3 { proposal(test,j); } }
    else if test == "blocks" || test == "catches" || test == "rec" || test == "countdown" || test == "branch" { nested(test,0); }
    else if test == "boundary" { nested(test,127); nested(test,128); }
    else if test == "slots" { nested(test,63); nested(test,64); }
    else { proposal(test,0); }
    print("passed ",test);
}
