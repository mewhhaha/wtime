// Public call boundaries and GC lifetimes from wtime-runtime p029-p034.
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.host;
import runtime.exec;
import runtime.invoke;
import runtime.linker;
import runtime.inspect;
import runtime.typed;
import runtime.results;
import runtime.gc;

let NONE: wtype::Value[0] = [];
let EMPTY: wtype::ValType[0] = [];
fn i(n: i32) -> wtype::Value { wtype::val_i32(n) }
fn wide(n: i64) -> wtype::Value { wtype::val_i64(n) }

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed: ",label); exit(1); }
}

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn error(e: wtype::Error, kind: wtype::ErrorKind, msg: const u8[:] = "") {
    if e.kind != kind || (msg.len > 0 && msg != e.msg) {
        print("expected ",kind," ",msg,", got ",e.kind," ",e.msg);
        exit(1);
    }
}

fn init(eng: wrt::Engine&, depth: i64 = 128, heap: bool = true) {
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_call_depth = depth;
    if !heap { cfg.limits.max_gc_bytes = 0; }
    expect(wrt::engine_init(eng,cfg));
}

fn compile(eng: wrt::Engine&, label: const u8[:], directory: const u8[:] = "performance") -> wrt::ModuleHandle {
    var path: u8[>..] = [];
    format(path,args()[1],"/",directory,"/",label,".wasm");
    var bytes: u8[>..] = [];
    require(read_file(path,bytes),label);
    let m,e = wrt::engine_compile_module(eng,bytes);
    expect(e);
    return m;
}

fn instantiate(l: const wrt::Linker&, eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle) -> wrt::InstanceHandle {
    let inst,e = wrt::linker_instantiate(l,eng,s,m);
    expect(e);
    return inst;
}

fn load(eng: wrt::Engine&, s: wrt::Store&, label: const u8[:], directory: const u8[:] = "performance") -> wrt::InstanceHandle {
    let m = compile(eng,label,directory);
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    return instantiate(l,eng,s,m);
}

fn func(s: const wrt::Store&, inst: wrt::InstanceHandle, name: const u8[:]) -> wrt::FuncHandle {
    let f,e = wrt::store_export_func(s,inst,name);
    expect(e);
    return f;
}

fn item(s: const wrt::Store&, inst: wrt::InstanceHandle, name: const u8[:]) -> wrt::HostHandle {
    let h,e = wrt::store_export_handle(s,inst,name);
    expect(e);
    return h;
}

fn call(eng: wrt::Engine&, s: wrt::Store&, inst: wrt::InstanceHandle, name: const u8[:],
    params: const wtype::Value[:] = NONE) -> wrt::RunOutcome {
    let f = func(s,inst,name);
    return wrt::invoke_handle(eng,s,f,params);
}

fn returned(s: const wrt::Store&, out: wrt::RunOutcome, want: const wtype::Value[:]) {
    expect(out.err);
    require(out.kind == wrt::OutcomeKind.Returned && out.results_len == want.len,"result count");
    for v,j in want { require(s.last_results[out.results_start+j] == v,"result bits"); }
}

fn check(eng: wrt::Engine&, s: wrt::Store&, inst: wrt::InstanceHandle, name: const u8[:],
    params: const wtype::Value[:], want: const wtype::Value[:]) {
    let out = call(eng,s,inst,name,params);
    returned(s,out,want);
}

fn value(s: const wrt::Store&, out: wrt::RunOutcome) -> wtype::Value {
    expect(out.err);
    require(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1,"single result");
    return s.last_results[out.results_start];
}

fn collect(s: wrt::Store&, live: i64, reclaimed: i64 = -1) {
    let stats,e = wrt::store_collect(s);
    expect(e);
    if stats.live != live || (reclaimed >= 0 && stats.reclaimed != reclaimed) {
        print("live ",stats.live," expected ",live,", reclaimed ",stats.reclaimed," expected ",reclaimed);
        exit(1);
    }
    if live == 0 { require(s.gc_bytes == 0,"GC bytes after release"); }
}

fn bump(eng: wrt::Engine&, s: wrt::Store&, kind: u32) -> wrt::FuncHandle {
    let t: wtype::ValType[1] = [wtype::vt_i32()];
    let addr,e = wrt::store_create_host_func(eng,s,kind,0,t,t);
    expect(e);
    return wrt::func_handle(s,addr);
}

fn call_adder(eng: wrt::Engine&, s: wrt::Store&, inst: wrt::InstanceHandle, host: wrt::TypedHost<i32,i32>, delta: i32) {
    let run,ef = wrt::exported_typed_func<i32,i32>(eng,s,inst,"run");
    expect(ef);
    let result,er = wrt::call_typed_with_host<i32,i32>(eng,s,run,5) { k,id =>
        let e = wrt::reply_typed<i32,i32>(s,host,k,id) { n => wrt::typed_ok<i32>(n+delta) };
        wrt::stack_result(e)
    };
    expect(er);
    require(result == 5+delta,"typed import");
}

fn ownership() {
    var p = wdec::Module {};
    var q = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    var other = wrt::Engine {pool: q,..};
    init(eng);
    init(other);
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a,eng);
    wrt::store_init(b,eng);
    let first = bump(eng,a,1);
    let second = bump(eng,b,2);
    let m = compile(eng,"frames/import_control");
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    // Even a matching Store-local script binding must not fill a missing import.
    wrt::store_define_link(b,"env","bump",wrt::ExternVal {addr: second.addr,..});
    let _,missing = wrt::linker_instantiate(l,eng,b,m);
    error(missing,wtype::ErrorKind.Link,"missing import env.bump");
    expect(wrt::linker_define(l,"env","bump",first));
    error(wrt::linker_define(l,"env","bump",second),wtype::ErrorKind.Link,"duplicate definition");
    let _,foreign = wrt::linker_instantiate(l,eng,b,m);
    error(foreign,wtype::ErrorKind.Host,"foreign or stale handle");
    let x = instantiate(l,eng,a,m);
    let imported,e = wrt::store_instance_function(a,x,0);
    expect(e);
    require(imported == first,"original binding");
    let _,wrong = wrt::store_export_handle(b,x,"run");
    error(wrong,wtype::ErrorKind.Host);
    var own = wrt::Linker {};
    wrt::linker_init(own,other);
    let _,mismatch = wrt::linker_instantiate(own,eng,a,m);
    error(mismatch,wtype::ErrorKind.Link,"engine mismatch");
    wrt::linker_init(own,eng);
    expect(wrt::linker_define(own,"unused","f",first));
    expect(wrt::linker_define(own,"env","bump",second));
    for _ in 2 {
        let y = instantiate(own,eng,b,m);
        let f,ef = wrt::store_instance_function(b,y,0);
        expect(ef);
        require(f == second,"independent binding");
        let _,bad = wrt::store_instance_function(b,x,0);
        error(bad,wtype::ErrorKind.Host);
    }
    var typed = wrt::Linker {};
    wrt::linker_init(typed,eng);
    let host,eh = wrt::register_typed_host_func<i32,i32>(typed,eng,b,"env","bump");
    expect(eh);
    let count = b.funcs.len;
    let _,dup = wrt::register_typed_host_func<i32,i32>(typed,eng,b,"env","bump");
    error(dup,wtype::ErrorKind.Link,"duplicate definition");
    require(b.funcs.len == count,"duplicate allocated a host");
    let z = instantiate(typed,eng,b,m);
    call_adder(eng,b,z,host,1);
    print("isolated linkers, typed registration and Store ownership");
}

fn reused_slots() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // Each run creates a private export of every kind and calls h.f during start.
    let m,em = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,4,1,96,0,0,2,7,1,1,'h',1,'f',0,0,
        3,2,1,0,4,4,1,112,0,1,5,3,1,0,1,13,3,1,0,0,6,6,1,127,0,65,0,11,
        7,21,5,1,'m',2,0,1,'t',1,0,1,'g',3,0,1,'e',4,0,1,'f',0,1,8,1,1,10,6,1,4,0,16,0,11]);
    expect(em);
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    let addr,eh = wrt::store_create_host_func(eng,s,7,0,EMPTY,EMPTY);
    expect(eh);
    expect(wrt::linker_define(l,"h","f",wrt::func_handle(s,addr)));
    var stale = wrt::InstanceHandle {};
    var previous: wrt::HostHandle[>..] = [];
    let _,failed = wrt::linker_instantiate_with_host(l,eng,s,m) { k,id =>
        require(k == 7 && id == 0,"start callback");
        stale = wrt::instance_handle(s,s.instances.len-1);
        let e = wrt::store_instance_exports(s,stale) { name,h =>
            require(h == item(s,stale,name),"start export");
            previous.push(h);
        };
        expect(e);
        wtype::err_new(wtype::ErrorKind.Host,"failed start")
    };
    error(failed,wtype::ErrorKind.Host,"failed start");
    require(previous.len == 5 && s.instances.len == 0,"private rollback");
    let live,ok = wrt::linker_instantiate_with_host(l,eng,s,m) { k,id =>
        require(k == 7 && id == 0,"reused host");
        wtype::err_ok()
    };
    expect(ok);
    require(live.index == stale.index,"instance slot reused");
    let _,old = wrt::store_export_func(s,stale,"f");
    error(old,wtype::ErrorKind.Host);
    var ty = wrt::ExternalType {};
    var count: i64 = 0;
    let e = wrt::store_instance_exports(s,live) { name,h =>
        let prior = previous[count];
        require(prior.addr == h.addr && prior.kind == h.kind && prior.generation != h.generation,name);
        error(wrt::store_external_type(eng,s,prior,ty),wtype::ErrorKind.Host);
        expect(wrt::store_external_type(eng,s,h,ty));
        count += 1;
    };
    expect(e);
    require(count == 5,"replacement exports");
    var bytes: u8[>..] = [];
    error(wrt::store_read_memory(s,previous[0],0,1,bytes),wtype::ErrorKind.Host);
    let _,table = wrt::store_read_table(s,previous[1],0);
    error(table,wtype::ErrorKind.Host);
    let _,global = wrt::store_get_global(s,previous[2]);
    error(global,wtype::ErrorKind.Host);
    let _,tag = wrt::store_create_exception(eng,s,previous[3],NONE);
    error(tag,wtype::ErrorKind.Host);
    var old_link = wrt::Linker {};
    wrt::linker_init(old_link,eng);
    expect(wrt::linker_define(old_link,"h","f",previous[4]));
    let _,reused = wrt::linker_instantiate(old_link,eng,s,m);
    error(reused,wtype::ErrorKind.Host,"foreign or stale handle");
    print("rolled back instance, function, memory, table, global and tag");
}

// p029, p030 and p032 pass the same values through direct calls, tail
// calls and reused frames. Check every returned bit, including negative zero.
fn frames(depth: i64) {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng,depth);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    if depth == 32 || depth == 128 {
        let frame = load(eng,s,"frames/guest_frame");
        let d = wtype::val_f64_bits(0xc002000000000000);
        check(eng,s,frame,"checked_target",[i(7),wide(9),wtype::val_f32_bits(0x3fc00000),d,
            wtype::val_v128(0x200000001,0x400000003)],[i(42)]);
        check(eng,s,frame,"echo_run",NONE,[i(-17),wide(9223372036854775807),wtype::val_f32_bits(0x80000000),d,
            wtype::val_v128(0xffffffff,0x6300000011)]);
        for _ in 2 { check(eng,s,frame,"run",NONE,[i(84)]); }
    }
    if depth == 128 {
        let multi = load(eng,s,"calls/direct-recursive-multivalue");
        check(eng,s,multi,"run",NONE,[i(7),wide(9)]);
        let good = load(eng,s,"calls/indirect-good");
        check(eng,s,good,"run",[i(5)],[i(12)]);
        let bad = load(eng,s,"calls/indirect-bad-signature");
        let trap = call(eng,s,bad,"run");
        require(trap.err.trap_code == wtype::TrapCode.IndirectCallTypeMismatch,"indirect signature");
    }
    if depth == 2 || depth == 128 {
        let tail = load(eng,s,"calls/tail-recursive");
        let repeats: i32[4] = [128,0,1,7];
        for n in repeats { check(eng,s,tail,"run",[i(n)],[i(23)]); }
    }
    if depth == 2 || depth == 64 {
        let r = load(eng,s,"frames/recursion");
        let repeats: i32[4] = [0,1,7,32];
        for n in repeats {
            check(eng,s,r,if depth == 2 { "tail" } else { "ordinary" },[i(n)],[i(n+42)]);
        }
        if depth == 2 {
            error(call(eng,s,r,"ordinary",[i(7)]).err,wtype::ErrorKind.ResourceLimit);
            let mixed = load(eng,s,"frames/tail_call");
            check(eng,s,mixed,"run",NONE,[i(42)]);
        }
    }
}

fn references(same_engine: bool) {
    var p = wdec::Module {};
    var q = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    var other = wrt::Engine {pool: q,..};
    init(eng,16);
    init(other,16);
    var s = wrt::Store {};
    var foreign = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"frames/reference_control");
    check(eng,s,inst,"run",NONE,[i(41)]);
    collect(s,0,1);
    let a = call(eng,s,inst,"make_s");
    let v = value(s,a);
    let b = call(eng,s,inst,"make_u");
    let wrong = value(s,b);
    require(v.ref_val.kind == wtype::RefKind.Struct && wrong.ref_val.kind == wtype::RefKind.Struct,"nominal values");
    error(call(eng,s,inst,"identity",[i(41)]).err,wtype::ErrorKind.Host);
    error(call(eng,s,inst,"identity",[wrong]).err,wtype::ErrorKind.Host);
    fn make(target: wrt::Engine&) -> wtype::Value {
        wrt::store_init(foreign,target);
        let x = load(target,foreign,"frames/reference_control");
        let out = call(target,foreign,x,"make_s");
        return value(foreign,out);
    }
    let external = if same_engine { make(eng) } else { make(other) };
    error(call(eng,s,inst,"identity",[external]).err,wtype::ErrorKind.Host);
    check(eng,s,inst,"identity",[v],[i(41)]);
    wrt::release_published(s,[v,wrong]);
    wrt::release_published(foreign,[external]);
    collect(s,0,2);
    collect(foreign,0,1);
}

// p029 grows the function arena while the callback owns a reference.
fn host_growth() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let m = compile(eng,"calls/reentry-gc-roots");
    let f,ef = wrt::store_create_module_host_func(eng,s,m,1,12,34);
    expect(ef);
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    expect(wrt::linker_define(l,"host","visit",wrt::func_handle(s,f)));
    let inst = instantiate(l,eng,s,m);
    let read = func(s,inst,"read");
    let run = func(s,inst,"run");
    var calls: i64 = 0;
    let out = wrt::invoke_handle_with_outcome(eng,s,run,NONE) { k,id =>
        require(k == 12 && id == 34,"module host");
        calls += 1;
        let arg = s.stack.pop();
        collect(s,1);
        for _ in 1024 {
            let _,e = wrt::store_create_host_func(eng,s,0,0,EMPTY,EMPTY);
            expect(e);
        }
        let nested = wrt::invoke_handle(eng,s,read,[arg]);
        returned(s,nested,[i(41)]);
        collect(s,1);
        wrt::stack_result(wtype::err_ok())
    };
    returned(s,out,[i(41)]);
    require(calls == 1,"one visit");
    collect(s,0,1);
}

fn imported(direct: bool, nested: bool) {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    let depth: i64 = if nested { if direct { 32 } else { 16 } } else { 128 };
    init(eng,depth);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var inner = wrt::FuncHandle {};
    if nested {
        let x = load(eng,s,"frames/guest_frame");
        inner = func(s,x,"run");
    }
    let m = compile(eng,if direct { "calls/imported-direct" } else { "frames/import_control" });
    let group = if direct { "host" } else { "env" };
    let f = bump(eng,s,8);
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    expect(wrt::linker_define(l,group,"bump",f));
    let inst = instantiate(l,eng,s,m);
    let run = func(s,inst,"run");
    var calls: i64 = 0;
    let out = wrt::invoke_handle_with_outcome(eng,s,run,[i(5)]) { k,id =>
        require(k == 8 && id == 0,"host id");
        let top = s.stack.len-1;
        require(s.stack[top] == i(5),"outer argument");
        if nested {
            let result = wrt::invoke_handle(eng,s,inner,NONE);
            returned(s,result,[i(84)]);
            require(s.stack.len == top+1 && s.stack[top] == i(5),"outer argument after reentry");
        }
        calls += 1;
        s.stack[top] = i(if direct || nested { 6 } else { 8 });
        wrt::stack_result(wtype::err_ok())
    };
    returned(s,out,[i(if direct { 10 } else if nested { 6 } else { 8 })]);
    require(calls == 1,"one imported call");
    error(wrt::invoke_handle(eng,s,f,[wide(5)]).err,wtype::ErrorKind.Host,"function value type mismatch");
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    error(wrt::invoke_handle(eng,other,f,NONE).err,wtype::ErrorKind.Host,"foreign or stale handle");
    let t: wtype::ValType[1] = [wtype::vt_i64()];
    let addr,eh = wrt::store_create_host_func(eng,other,9,0,t,t);
    expect(eh);
    var wrong = wrt::Linker {};
    wrt::linker_init(wrong,eng);
    let name = if direct { "f" } else { "bump" };
    expect(wrt::linker_define(wrong,group,name,wrt::func_handle(other,addr)));
    let bad = if direct { compile(eng,"calls/host-type-import") } else { m };
    let _,el = wrt::linker_instantiate(wrong,eng,other,bad);
    error(el,wtype::ErrorKind.Link,"function import type mismatch");
}

// p031 exercises the same Store after depth, guest and callback failures.
fn recovery() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng,2);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let r = load(eng,s,"frames/recursion");
    error(call(eng,s,r,"ordinary",[i(7)]).err,wtype::ErrorKind.ResourceLimit);
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    let trap,et = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,
        7,7,1,3,'r','u','n',0,0,10,5,1,3,0,0,11]);
    expect(et);
    let guest = instantiate(l,eng,s,trap);
    error(call(eng,s,guest,"run").err,wtype::ErrorKind.Trap);
    let host = bump(eng,s,42);
    expect(wrt::linker_define(l,"env","bump",host));
    let m = compile(eng,"frames/import_control");
    let inst = instantiate(l,eng,s,m);
    let run = func(s,inst,"run");
    let failure = wrt::invoke_handle_with_outcome(eng,s,run,[i(5)]) { k,id =>
        require(k == 42 && id == 0,"failing callback");
        wrt::host_error("p031 test callback failure")
    };
    error(failure.err,wtype::ErrorKind.Host,"p031 test callback failure");
    let plain = load(eng,s,"frames/guest_frame");
    check(eng,s,plain,"run",NONE,[i(84)]);
    let caught = load(eng,s,"caught_ref_to_function","exception_root");
    let out = call(eng,s,caught,"run");
    let ref = value(s,out);
    collect(s,1);
    check(eng,s,caught,"read",[ref],[i(91)]);
    wrt::release_published(s,[ref]);
    collect(s,0,1);
}

fn detached() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng,16);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let provider = load(eng,s,"bench_wasm/integration/cross_module_provider");
    var l = wrt::Linker {};
    wrt::linker_init(l,eng);
    expect(wrt::linker_define(l,"provider","yield",item(s,provider,"yield")));
    let m = compile(eng,"bench_wasm/integration/cross_module_consumer");
    let consumer = instantiate(l,eng,s,m);
    let suspended = call(eng,s,consumer,"run");
    expect(suspended.err);
    require(suspended.kind == wrt::OutcomeKind.Suspended && suspended.results_len == 0,"suspension");
    require(wrt::continuation_bytes(s) > 0,"captured bytes");
    let v = wtype::val_ref(suspended.continuation);
    var token,e = wrt::root_value(s,v);
    expect(e);
    wrt::release_published(s,[v]);
    let other = load(eng,s,"frames/guest_frame");
    check(eng,s,other,"run",NONE,[i(84)]);
    collect(s,1);
    check(eng,s,consumer,"resume",[v],[i(77)]);
    error(call(eng,s,consumer,"resume",[v]).err,wtype::ErrorKind.Trap);
    expect(wrt::release_root(s,token));
    collect(s,0);
    require(wrt::continuation_bytes(s) == 0,"detached segment release");
}

// p033 changes table targets after a successful call and checks that
// reference validation and collection still work after an error.
fn retarget() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let x = load(eng,s,"gc/changed_indirect_target");
    let table = item(s,x,"table");
    for _ in 2 { check(eng,s,x,"run",NONE,[i(11)]); }
    check(eng,s,x,"set_second",NONE,NONE);
    for _ in 2 { check(eng,s,x,"run",NONE,[i(22)]); }
    check(eng,s,x,"set_bad",NONE,NONE);
    let trap = call(eng,s,x,"run");
    require(trap.err.kind == wtype::ErrorKind.Trap
        && trap.err.trap_code == wtype::TrapCode.IndirectCallTypeMismatch,"changed indirect target");
    check(eng,s,x,"set_first",NONE,NONE);
    check(eng,s,x,"run",NONE,[i(11)]);
    let entry,e = wrt::store_read_table(s,table,0);
    expect(e);
    require(entry.kind == wtype::ValKind.Ref,"restored entry");
}

fn lifecycle(exact: bool) {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let x = load(eng,s,if exact { "gc/nominal_exact_casts" } else { "gc/typed_function_refs" });
    let counts: i32[4] = [0,1,17,32];
    for n in counts {
        let expected = if exact { 2*n } else { n*(n+1)/2 };
        check(eng,s,x,"run",[i(n)],[i(expected)]);
        collect(s,0,if exact { n } else { 0 });
    }
    if exact {
        error(call(eng,s,x,"run",[wide(1)]).err,wtype::ErrorKind.Host);
        var other = wrt::Store {};
        wrt::store_init(other,eng);
        let f = func(s,x,"run");
        error(wrt::invoke_handle(eng,other,f,[i(1)]).err,wtype::ErrorKind.Host);
        check(eng,s,x,"run",[i(1)],[i(2)]);
        collect(s,0,1);
    }
}

// p034 uses module-local type numbers that exceed the narrow encodings,
// including two fields that alias the same leaf after canonicalization.
fn packed(eng: wrt::Engine&, path: const u8[:], struct_field: bool, n: i32) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let x = load(eng,s,path);
    let out = call(eng,s,x,if struct_field { "run_struct" } else { "run" },[i(n)]);
    returned(s,out,[i(255*n)]);
    collect(s,0,1);
}

fn layouts() {
    for j in 3 {
        let path = if j == 0 { "gc/packed_gc_types_16" }
            else if j == 1 { "gc/packed_gc_types_256" } else { "gc/packed_gc_types_1024" };
        for k in 4 {
            var p = wdec::Module {};
            var eng = wrt::Engine {pool: p,..};
            init(eng);
            packed(eng,path,k >= 2,if k%2 == 0 { 0 } else { 17 });
        }
    }
    for j in 3 {
        var p = wdec::Module {};
        var eng = wrt::Engine {pool: p,..};
        init(eng);
        if j == 2 { let _ = compile(eng,"gc/canonical_seed"); }
        if j > 0 {
            var s = wrt::Store {};
            wrt::store_init(s,eng);
            let x = load(eng,s,"gc/packed_gc_types_1024");
            check(eng,s,x,"run",[i(17)],[i(4335)]);
            collect(s,0,1);
            check(eng,s,x,"run_struct",[i(17)],[i(4335)]);
            collect(s,0,1);
        }
        var second = wrt::Store {};
        wrt::store_init(second,eng);
        let equal = load(eng,second,"gc/equal_heap_fields_256");
        check(eng,second,equal,"run",NONE,[i(14)]);
        collect(second,0,2);
    }
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng,128,false);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let x = load(eng,s,"gc/packed_gc_types_256");
    for j in 2 {
        let out = call(eng,s,x,if j == 0 { "run" } else { "run_struct" },[i(0)]);
        error(out.err,wtype::ErrorKind.ResourceLimit);
        collect(s,0,0);
    }
}

// t007 checks publication of 1,000 scalar host results. Also hold an older
// dynamic result throughout the loop to detect invalidation of borrowed slots.
fn scalar_slots() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let frame = load(eng,s,"frames/guest_frame");
    let older = call(eng,s,frame,"echo_run");
    expect(older.err);
    let initial = s.last_results.len;
    let host,eh = wrt::wrap_host_func<wrt::Unit,i32>(eng,s);
    expect(eh);
    let guest,eg = wrt::exported_typed_func<wrt::Unit,i32>(eng,s,frame,"run");
    expect(eg);
    var owned = wrt::OwnedOutcome {};
    for _ in 1000 {
        let v,ev = wrt::call_typed_host<wrt::Unit,i32>(eng,s,host,wrt::Unit {}) { arg =>
            let _ = arg;
            wrt::typed_ok<i32>(7)
        };
        expect(ev);
        require(v == 7,"typed scalar");
        let answer,ea = wrt::call_typed<wrt::Unit,i32>(eng,s,guest,wrt::Unit {});
        expect(ea);
        require(answer == 84,"typed guest");
        let e = wrt::invoke_into_with_host(eng,s,host.fn_handle.func,NONE,owned) { k,id =>
            let reply = wrt::reply_typed<wrt::Unit,i32>(s,host,k,id) { arg =>
                let _ = arg;
                wrt::typed_ok<i32>(7)
            };
            wrt::stack_result(reply)
        };
        expect(e);
        require(owned.kind == wrt::OutcomeKind.Returned && owned.values.len == 1 && owned.values[0] == i(7),"owned scalar");
        expect(wrt::release_outcome(s,owned));
        require(s.published.len == 0 && s.last_results.len == initial,"retained scalar slots");
    }
    returned(s,older,[i(-17),wide(9223372036854775807),wtype::val_f32_bits(0x80000000),
        wtype::val_f64_bits(0xc002000000000000),wtype::val_v128(0xffffffff,0x6300000011)]);
}

fn owned_results() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    var other = wrt::Store {};
    wrt::store_init(s,eng);
    wrt::store_init(other,eng);
    let refs = load(eng,s,"frames/reference_control");
    let create = func(s,refs,"make_s");
    let read = func(s,refs,"identity");
    var a = wrt::OwnedOutcome {};
    var b = wrt::OwnedOutcome {};
    expect(wrt::invoke_into(eng,s,create,NONE,a));
    require(a.values.len == 1 && a.values[0].ref_val.kind == wtype::RefKind.Struct,"owned object");
    error(wrt::invoke_into(eng,s,create,NONE,a),wtype::ErrorKind.Host);
    error(wrt::release_outcome(other,a),wtype::ErrorKind.Host);
    collect(s,1);
    expect(wrt::invoke_into(eng,s,read,a.values,b));
    require(b.values.len == 1 && b.values[0] == i(41),"owned reference argument");
    expect(wrt::release_outcome(s,a));
    error(wrt::release_outcome(s,a),wtype::ErrorKind.Host);
    collect(s,0,1);
    require(b.values[0] == i(41),"independent result lifetime");
    expect(wrt::release_outcome(s,b));

    let ex = load(eng,s,"uncaught","exceptions");
    expect(wrt::invoke_into(eng,s,func(s,ex,"f"),NONE,a));
    require(a.kind == wrt::OutcomeKind.Exception,"owned exception");
    let _,ec = wrt::store_collect(s);
    expect(ec);
    let tag,et = wrt::store_exception_tag(s,a.exception);
    expect(et);
    require(tag == item(s,ex,"e"),"owned exception tag");
    expect(wrt::release_outcome(s,a));
    collect(s,0);

    let continuation = load(eng,s,"branch/captured_try_table_one");
    expect(wrt::invoke_into(eng,s,func(s,continuation,"run"),NONE,a));
    require(a.kind == wrt::OutcomeKind.Suspended && a.values.len == 1 && a.values[0] == i(7),"owned suspension");
    collect(s,1);
    expect(wrt::invoke_into(eng,s,func(s,continuation,"resume"),[wtype::val_ref(a.continuation)],b));
    require(b.kind == wrt::OutcomeKind.Returned && b.values.len == 1 && b.values[0] == i(29),"owned resume");
    expect(wrt::release_outcome(s,b));
    expect(wrt::release_outcome(s,a));
    collect(s,0);
    require(wrt::continuation_bytes(s) == 0 && s.last_results.len == 0 && s.published.len == 0,"released outcomes");
}

fn host_references() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a,eng);
    wrt::store_init(b,eng);
    let first,ef = wrt::store_create_host_func(eng,a,0,0,EMPTY,EMPTY);
    expect(ef);
    let refs: wtype::ValType[1] = [wtype::vt_funcref()];
    let identity,ei = wrt::store_create_host_func(eng,b,0,1,refs,refs);
    expect(ei);
    let foreign = wtype::val_ref(wrt::store_func_ref(a,first));
    var result = wrt::OwnedOutcome {};
    var entered = false;
    let invalid = wrt::invoke_into_with_host(eng,b,wrt::func_handle(b,identity),[foreign],result) { k,id =>
        let _ = k;
        let _ = id;
        entered = true;
        wrt::stack_result(wtype::err_ok())
    };
    error(invalid,wtype::ErrorKind.Host);
    require(!entered && result.owner == 0,"foreign host argument reached callback");

    let m,em = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,3,1,95,0]);
    expect(em);
    let object,eo = wrt::gc_alloc_struct(eng,b,m.index,0,NONE,false,wtype::RefVal {});
    expect(eo);
    let v = wtype::val_ref(object);
    let types: wtype::ValType[1] = [wtype::vt_ref(wtype::RefType {nullable: false,heap: wtype::heap_abstract(wtype::HeapKind.Any)})];
    let visit,ev = wrt::store_create_host_func(eng,b,1,0,types,EMPTY);
    expect(ev);
    let save,es = wrt::store_create_host_func(eng,b,1,1,EMPTY,types);
    expect(es);
    let nested = wrt::invoke_into_with_host(eng,b,wrt::func_handle(b,visit),[v],result) { k,id =>
        require(k == 1 && id == 0 && b.stack.pop() == v,"object argument");
        collect(b,1);
        expect(wrt::gc_check(b,object));
        wrt::stack_result(wtype::err_ok())
    };
    expect(nested);
    expect(wrt::release_outcome(b,result));
    let publish = wrt::invoke_into_with_host(eng,b,wrt::func_handle(b,save),NONE,result) { k,id =>
        require(k == 1 && id == 1,"object result");
        b.stack.push(v);
        wrt::stack_result(wtype::err_ok())
    };
    expect(publish);
    require(result.values.len == 1 && result.values[0] == v,"published object");
    collect(b,1);
    expect(wrt::release_outcome(b,result));
    collect(b,0,1);
}

fn forwarded_payload() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let x = load(eng,s,"branch/captured_try_table_one");
    let host,eh = wrt::store_create_host_func(eng,s,0,0,EMPTY,[wtype::vt_i32()]);
    expect(eh);
    var outer = wrt::OwnedOutcome {};
    var saved = wrt::RunOutcome {};
    let e = wrt::invoke_into_with_host(eng,s,wrt::func_handle(s,host),NONE,outer) { k,id =>
        let _ = k;
        let _ = id;
        saved = call(eng,s,x,"run");
        saved
    };
    expect(e);
    require(outer.kind == wrt::OutcomeKind.Suspended && outer.continuation == saved.continuation,"forwarded suspension");
    expect(wrt::release_outcome(s,outer));
    collect(s,1);
    require(saved.results_start < s.last_results.len && s.last_results[saved.results_start] == i(7),"nested borrowed payload");
    wrt::release_published(s,[wtype::val_ref(saved.continuation)]);
    collect(s,0);
}

// p047 and p050 use separate reproducible integer streams. Accumulate
// in u64, masking after each operation to get WebAssembly i32 wrapping.
fn wrapping_calls() {
    var p = wdec::Module {};
    var eng = wrt::Engine {pool: p,..};
    init(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let add = load(eng,s,"p047/p047_local_add");
    let set = load(eng,s,"p047/p047_const_local_set");
    let leaf = load(eng,s,"p050/stack_calls");
    let mask: u64 = 0xffffffff;
    let edges: u64[7] = [0x80000000,0x7fffffff,mask,0,1,7,0x40000000];
    var left: u64 = 0xf1175a01;
    var x: u64 = 0x50abcdef;
    for j in 263 {
        var a = left;
        var b = x;
        if j < edges.len {
            a = edges[j];
            b = if j == 5 { 5 } else { a };
        } else {
            left = (left ^ (left << 13)) & mask;
            left = left ^ (left >> 17);
            left = (left ^ (left << 5)) & mask;
            x = (x*1664525+1013904223) & mask;
            a = left;
            b = x;
        }
        let r = (((a << 11) | (a >> 21)) + 0x1234567) & mask;
        check(eng,s,add,"run",[i(a as! i32),i(r as! i32)],[i((a+r) as! i32)]);
        check(eng,s,set,"run",[i(a as! i32)],[i((a+0x7fffffff) as! i32)]);
        check(eng,s,leaf,"run",[i(b as! i32)],[i((b*3+92) as! i32)]);
    }
    let mixed = load(eng,s,"p047/p047_mixed_externref_local");
    check(eng,s,mixed,"run",[i(1)],[i(-2147483648)]);
    let trapped = call(eng,s,leaf,"division_by_zero",[i(5)]);
    require(trapped.err.trap_code == wtype::TrapCode.IntegerDivisionByZero,"leaf division trap");
    check(eng,s,leaf,"nested_call",[i(5)],[i(16)]);
    let acc = load(eng,s,"p047/accumulator");
    let dependent = load(eng,s,"p047/dependent");
    let direct = load(eng,s,"p050/direct_calls");
    let recursion = load(eng,s,"p050/ordinary_recursion");
    let counts: i64[6] = [0,1,17,32,1024,10000];
    for n in counts {
        var v: u64 = 1;
        var step: u64 = 1;
        for _ in n {
            v = (v*1664525+1013904223) & mask;
            step = (step*3+1) & mask;
        }
        let input: wtype::Value[1] = [i(n as i32)];
        check(eng,s,acc,"run",input,[i((n*(n-1)/2) as i32)]);
        check(eng,s,dependent,"run",input,[i(v as! i32)]);
        check(eng,s,direct,"run",input,[i(step as! i32)]);
        if n == 17 { check(eng,s,recursion,"run",input,[i(step as! i32)]); }
    }
    let consumer = compile(eng,"p050/imported_leaf");
    var links = wrt::Linker {};
    wrt::linker_init(links,eng);
    expect(wrt::linker_define(links,"env","leaf",func(s,leaf,"step")));
    let guest = instantiate(links,eng,s,consumer);
    check(eng,s,guest,"run",[i(5)],[i(16)]);
    var host_links = wrt::Linker {};
    wrt::linker_init(host_links,eng);
    let host,eh = wrt::register_typed_host_func<i32,i32>(host_links,eng,s,"env","leaf");
    expect(eh);
    let wrapped = instantiate(host_links,eng,s,consumer);
    call_adder(eng,s,wrapped,host,7);
}

// p057, p058 and p130-p132 in a default build. Preparation must give
// the same results and memory effects through both public policies.
fn default_calls() {
    var q = wdec::Module {};
    var disabled = wrt::Engine {pool: q,..};
    error(wrt::engine_init_with_policy(disabled,wtype::config_default(),wrt::ExecutionPolicy.Register),
        wtype::ErrorKind.DisabledFeature);
    for mode in 3 {
        var p = wdec::Module {};
        var eng = wrt::Engine {pool: p,..};
        if mode == 0 { expect(wrt::engine_init(eng,wtype::config_default())); }
        else {
            let policy = if mode == 1 { wrt::ExecutionPolicy.Decoded } else { wrt::ExecutionPolicy.Portable };
            expect(wrt::engine_init_with_policy(eng,wtype::config_default(),policy));
        }
        require(wrt::execution_policy(eng) == wrt::ExecutionPolicy.Decoded,"default policy");
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let nums = load(eng,s,"p058/numeric_slots");
        check(eng,s,nums,"run",[i(21),i(4)],[i(14)]);
        let edges = load(eng,s,"p058/edge_values");
        check(eng,s,edges,"run",NONE,[i(7),wide(9)]);
        let direct = load(eng,s,"p064/direct_call");
        check(eng,s,direct,"run",[i(21)],[i(66)]);
        let memory = item(s,direct,"memory");
        var bytes: u8[>..] = [];
        expect(wrt::store_read_memory(s,memory,8,4,bytes));
        require(bytes.len == 4 && bytes[0] == 21 && bytes[1] == 0 && bytes[2] == 0 && bytes[3] == 0,
            "direct call memory");
    }
}

fn main() {
    wrapping_calls();
    print("p047 and p050 integer overflow, loops and leaf calls");
    default_calls();
    print("p057, p058 and p130-p132 default policies, numeric slots and call effects");
    host_references();
    forwarded_payload();
    scalar_slots();
    owned_results();
    print("owned outcomes and 1000 calls per scalar path");
    ownership();
    reused_slots();
    let depths: i64[4] = [2,32,64,128];
    for depth in depths { frames(depth); }
    for j in 2 {
        references(j == 0);
        imported(j == 0,false);
        imported(j == 0,true);
    }
    host_growth();
    print("p029, p030 and p032 direct and indirect calls, arguments, tail depth and host growth");
    recovery();
    detached();
    print("p031 Store recovery and detached continuation");
    retarget();
    lifecycle(true);
    lifecycle(false);
    print("p033 table mutation, nominal casts and typed function references");
    layouts();
    print("p034 packed layouts, aliased fields, canonical history and GC limit");
}
