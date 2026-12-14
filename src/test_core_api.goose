// wtime-runtime/tests/{core,exceptions,exception_root_safety}.rs.
// Read the reference checkout's fixtures directly.
import std;
import os;
import binary;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.inspect;
import runtime.host_gc;
import runtime.host;
import runtime.gc;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed: ",label); exit(1); }
}

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn load(eng: wrt::Engine&, s: wrt::Store&, label: const u8[:], directory: i64 = 1) -> i64 {
    let argv = args();
    var path: u8[>..] = [];
    format(path,argv[directory],"/",label,".wasm");
    var bytes: u8[>..] = [];
    require(read_file(path,bytes),label);
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    return inst;
}

fn item(s: const wrt::Store&, inst: i64, name: const u8[:]) -> wrt::HostHandle {
    let h,e = wrt::store_export_handle(s,inst,name);
    expect(e);
    return h;
}

fn func(s: const wrt::Store&, inst: i64, name: const u8[:]) -> wrt::FuncHandle {
    let h,e = wrt::store_export_func(s,inst,name);
    expect(e);
    return h;
}

fn result(s: const wrt::Store&, out: wrt::RunOutcome) -> wtype::Value {
    expect(out.err);
    require(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1,"one result");
    return s.last_results[out.results_start];
}

fn bytes_equal(a: const u8[:], b: const u8[:]) -> bool { a == b }
fn i(n: i32) -> wtype::Value { wtype::val_i32(n) }
fn d(n: f64) -> wtype::Value { wtype::val_f64_bits(binary::bits_of_f64(n)) }
let EMPTY: wtype::Value[0] = [];

fn core() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"core");
    fn call(name: const u8[:], args: const wtype::Value[:]) -> wrt::RunOutcome {
        let f = func(s,inst,name);
        return wrt::invoke_handle(eng,s,f,args);
    }
    fn value(name: const u8[:], args: const wtype::Value[:]) -> wtype::Value {
        let out = call(name,args);
        return result(s,out);
    }
    let minimum = i(-2147483648);
    require(value("add",[i(2147483647),i(1)]) == minimum,"wrapping");
    require(call("div",[minimum,i(-1)]).err.kind == wtype::ErrorKind.Trap,"overflow");
    require(call("div",[i(1),i(0)]).err.kind == wtype::ErrorKind.Trap,"division by zero");
    require(value("factorial",[i(8)]) == i(40320),"recursion");
    require(value("sum",[i(100)]) == i(5050),"branch loop");
    require(value("store-load",[i(3),i(0x12345678)]) == i(0x12345678),"unaligned");
    require(call("store-load",[i(65534),i(7)]).err.kind == wtype::ErrorKind.Trap,"bounds");
    let mem = item(s,inst,"memory");
    var buf: u8[>..] = [];
    expect(wrt::store_read_memory(s,mem,3,4,buf));
    require(bytes_equal(buf,[0x78,0x56,0x34,0x12]),"little endian");
    buf.clear();
    expect(wrt::store_read_memory(s,mem,65534,2,buf));
    require(bytes_equal(buf,[0,0]),"no partial write");
    require(value("grow",[i(1)]) == i(1) && value("grow",[i(1)]) == i(-1),"growth limit");
    buf.clear();
    expect(wrt::store_read_memory(s,mem,65536,16,buf));
    let zero: u8[16] = [0;16];
    require(buf == zero,"zero initialization");
    require(value("trunc",[d(-2147483648.75)]) == minimum,"signed truncation");
    require(call("trunc",[wtype::val_f64_bits(0x7ff8000000000000)]).err.kind == wtype::ErrorKind.Trap,"NaN");
    require(value("unsigned-f64",[wtype::val_i64(-1)]) == wtype::val_f64_bits(0x43f0000000000000),"unsigned f64");
    let negative_zero = wtype::val_f64_bits(0x8000000000000000);
    require(value("nearest",[d(2.5)]) == d(2.0) && value("nearest",[d(3.5)]) == d(4.0),"nearest even");
    require(value("nearest",[d(-0.5)]) == negative_zero,"round to negative zero");
    require(value("min",[d(0.0),negative_zero]) == negative_zero,"min negative zero");
    require(value("count",EMPTY) == i(1) && value("count",EMPTY) == i(2),"mutable instance");
    let add = func(s,inst,"add");
    require(call("add",EMPTY).err.kind == wtype::ErrorKind.Host,"argument count");
    require(call("add",[d(1.0),i(2)]).err.kind == wtype::ErrorKind.Host,"argument types");
    let _,bad = wrt::store_export_func(s,inst,"memory");
    require(bad.kind == wtype::ErrorKind.Link,"wrong external kind");
    var foreign_pool = wdec::Module {};
    var foreign_engine = wrt::Engine {pool: foreign_pool,..};
    expect(wrt::engine_init(foreign_engine,wtype::config_default()));
    var foreign = wrt::Store {};
    wrt::store_init(foreign,foreign_engine);
    let cross = wrt::invoke_handle(foreign_engine,foreign,add,[i(1),i(2)]);
    require(cross.err.kind == wtype::ErrorKind.Host,"other engine");

    // Also populate the same slot in the other Store. Bounds alone
    // must not allow the call even when the function type matches.
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    let second = load(eng,other,"core");
    let local = func(other,second,"add");
    require(local.addr == add.addr && local.store != add.store,"equal slots");
    require(wrt::invoke_handle(eng,other,add,[i(1),i(2)]).err.kind == wtype::ErrorKind.Host,"foreign Store");
    let valid = wrt::invoke_handle(eng,other,local,[i(1),i(2)]);
    require(result(other,valid) == i(3),"local handle still usable");
    print("core t035 t039 t048 t051 t052 t054 t055 t056");
}

fn grow_atomic() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"grow-then-atomic");
    let mem = item(s,inst,"m");
    expect(wrt::store_write_memory(s,mem,0,[1,2,3,4]));
    fn run(name: const u8[:], n: i32) -> wtype::Value {
        let out = wrt::invoke_handle(eng,s,func(s,inst,name),[i(n)]);
        return result(s,out);
    }
    var ty = wrt::ExternalType {};
    expect(wrt::store_external_type(eng,s,mem,ty));
    require(ty.memory.limits.min == 4 && ty.memory.page_size_log2 == 0,"byte page memory");
    require(run("grow",1) == i(4),"grow by one byte");
    expect(wrt::store_external_type(eng,s,mem,ty));
    require(ty.memory.limits.min == 5,"live memory size");
    require(run("load",0) == i(0x04030201) && run("aload",0) == i(0x04030201),"atomic conversion");
    var buf: u8[>..] = [];
    expect(wrt::store_read_memory(s,mem,0,5,buf));
    require(bytes_equal(buf,[1,2,3,4,0]),"atomic contents");
    print("growth before atomic access");
}

fn fused_pairs() {
    for fuel in 25 {
        var pool = wdec::Module {};
        var eng = wrt::Engine {pool: pool,..};
        var cfg = wtype::config_default();
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = fuel as u64;
        expect(wrt::engine_init(eng,cfg));
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let inst = load(eng,s,"fused-pairs");
        let out = wrt::invoke_handle(eng,s,func(s,inst,"f"),[i(10)]);
        if fuel == 24 { require(result(s,out) == i(53),"exact fuel"); }
        else { require(out.err.kind == wtype::ErrorKind.ResourceLimit && find(out.err.msg,"fuel") >= 0,"fuel exhausted"); }
    }
    print("fused pairs fuel 0 through 24");
}

fn exception_case(file: const u8[:], outcome: wrt::OutcomeKind) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,file);
    let out = wrt::invoke_handle(eng,s,func(s,inst,"f"),EMPTY);
    require(out.kind == outcome,file);
    if outcome == wrt::OutcomeKind.Returned {
        require(result(s,out) == i(42),file);
    } else if outcome == wrt::OutcomeKind.Exception {
        let tag,et = wrt::store_exception_tag(s,out.exception);
        expect(et);
        require(tag == item(s,inst,"e"),"tag identity");
        var payload: wtype::Value[>..] = [];
        expect(wrt::store_exception_payload(s,out.exception,payload));
        require(payload.len == 1 && payload[0] == i(42),"uncaught payload");
    } else {
        require(out.err.kind == wtype::ErrorKind.Trap,"traps cannot be caught");
    }
}

fn host_throw() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let empty: wtype::ValType[0] = [];
    let tag,et = wrt::store_create_tag(s,[wtype::vt_i32()],empty);
    expect(et);
    let ex,ee = wrt::store_create_exception(eng,s,tag,[i(7)]);
    expect(ee);
    expect(wrt::store_add_host_func(eng,s,"m","raise",1,2,empty,empty));
    wrt::store_define_link(s,"m","e",wrt::ExternVal {kind: tag.kind,addr: tag.addr});
    let inst = load(eng,s,"exceptions/host");
    let out = wrt::invoke_handle_with_outcome(eng,s,func(s,inst,"f"),EMPTY) { k,id =>
        require(k == 1 && id == 2,"host dispatch");
        wrt::RunOutcome {kind: wrt::OutcomeKind.Exception,exception: ex,..}
    };
    require(result(s,out) == i(7),"host throw");
}

fn caught_reference() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"exception_root/caught_ref_to_function");
    let out = wrt::invoke_handle(eng,s,func(s,inst,"run"),EMPTY);
    let ref = result(s,out);
    // Collect immediately, before the next operation could root the value.
    let retained,ec = wrt::store_collect(s);
    expect(ec);
    require(retained.live == 1,"published caught reference");
    let read = wrt::invoke_handle(eng,s,func(s,inst,"read"),[ref]);
    require(result(s,read) == i(91),"read retained reference");
    wrt::release_published(s,[ref]);
    let released,er = wrt::store_collect(s);
    expect(er);
    require(released.reclaimed == 1 && released.live == 0 && s.gc_bytes == 0,"release caught reference");
    print("caught reference retained and released");
}

fn failed_start() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // (import "m" "h" (func)) (func (export "start") call 0 unreachable) (start 1)
    let m,ec = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,4,1,96,0,0,
        2,7,1,1,'m',1,'h',0,0,3,2,1,0,7,9,1,5,'s','t','a','r','t',0,1,8,1,1,
        10,7,1,5,0,16,0,0,11]);
    expect(ec);
    let none: wtype::ValType[0] = [];
    expect(wrt::store_add_host_func(eng,s,"m","h",0,0,none,none));
    var previous = wrt::FuncHandle {};
    let _,error = wrt::instantiate_module_with_host(eng,s,m) { k,id =>
        let _ = k;
        let _ = id;
        previous = func(s,s.instances.len-1,"start");
        wtype::err_ok()
    };
    require(error.kind == wtype::ErrorKind.Trap && s.instances.len == 0,"rollback");
    let inst = load(eng,s,"core");
    let add = func(s,inst,"add");
    require(previous.store == add.store && previous.addr == add.addr && previous.generation != add.generation,"reused slot");
    let stale = wrt::invoke_handle(eng,s,previous,[i(1),i(2)]);
    require(stale.err.kind == wtype::ErrorKind.Host,"stale start handle");
    let live = wrt::invoke_handle(eng,s,add,[i(1),i(2)]);
    require(result(s,live) == i(3),"reused function");
    print("failed start and function slot reuse");
}

// p020 in wtime-runtime/tests/performance covers observable state at instruction boundaries.
fn accounting(test: const u8[:], fuel: u64) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = wtype::config_default();
    if test == "tail" || test == "ordinary" {
        cfg = wtype::config_all_phase3();
        cfg.limits.max_call_depth = 16;
    } else if test != "cancel" {
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = fuel;
        if test == "stack" { cfg.limits.max_stack_height = 2; }
    }
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    if test == "cancel" || test == "store" {
        var inst: i64 = 0;
        var expected: u8 = 0;
        if test == "cancel" {
            let empty: wtype::ValType[0] = [];
            expect(wrt::store_add_host_func(eng,s,"host","stop",0,0,empty,empty));
            inst = load(eng,s,"performance/accounting/host_then_store");
            let out = wrt::invoke_handle_with_outcome(eng,s,func(s,inst,"run"),EMPTY) { k,id =>
                require(k == 0 && id == 0,"cancel callback");
                wrt::store_cancel(s);
                wrt::RunOutcome {}
            };
            require(out.err.msg == "execution cancelled","stop before store");
        } else {
            inst = load(eng,s,"performance/cursor/store_successor");
            let out = wrt::invoke_handle(eng,s,func(s,inst,"run"),EMPTY);
            if fuel < 6 {
                require(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "fuel exhausted","fuel before return");
            } else { require(result(s,out) == i(7),"successor"); }
            if fuel >= 3 { expected = 7; }
        }
        verify_image(s,inst,expected,0);
    } else if test == "stack" {
        let inst = load(eng,s,"performance/accounting/transient_stack");
        let out = wrt::invoke_handle(eng,s,func(s,inst,"run"),EMPTY);
        if fuel == 4 { require(out.err.msg == "fuel exhausted","fuel before stack"); }
        else { require(out.err.msg == "operand stack limit",out.err.msg); }
    } else {
        let inst = load(eng,s,if test == "tail" { "performance/accounting/tail_calls" } else { "performance/accounting/ordinary_recursion" });
        let out = wrt::invoke_handle(eng,s,func(s,inst,"run"),[i(1024)]);
        if test == "tail" {
            var n: u32 = 1;
            for _ in 1024 { n = n*3+1; }
            require(result(s,out) == i(n as! i32),"tail depth");
        } else {
            require(out.err.kind == wtype::ErrorKind.ResourceLimit && find(out.err.msg,"call depth") >= 0,out.err.msg);
        }
    }
}

fn instruction_boundaries() {
    for fuel in 8 { accounting("store",fuel as u64); }
    accounting("cancel",0);
    accounting("tail",0);
    accounting("ordinary",0);
    accounting("stack",4);
    accounting("stack",5);
    print("p020 fuel, cancellation, transient stack and tail recursion");
}

fn borrowed_inputs() {
    // The Rust test drops its Module handle here. Goose instances refer to
    // immutable definitions in the live Engine after load returns.
    for budget in 7 {
        var pool = wdec::Module {};
        var eng = wrt::Engine {pool: pool,..};
        var cfg = wtype::config_all_phase3();
        cfg.limits.has_fuel = budget < 6;
        cfg.limits.fuel = budget as u64;
        expect(wrt::engine_init(eng,cfg));
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let inst = load(eng,s,"performance/borrow/vector_immediates");
        let select = func(s,inst,"select");
        if budget < 6 {
            wrt::reset_performance_counters(s);
            let out = wrt::invoke_handle(eng,s,select,[i(1)]);
            require(wrt::performance_counters(s).source_dispatches == budget as u64,"select dispatch count");
            if budget < 5 {
                require(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "fuel exhausted","select fuel");
            } else { require(result(s,out) == i(7),"select exact fuel"); }
            continue;
        }
        let table = func(s,inst,"table");
        let indices: i32[6] = [0,17,31,32,999,-1];
        for index in indices {
            let out = wrt::invoke_handle(eng,s,table,[i(index)]);
            require(result(s,out) == i(42),"branch table");
        }
        let conditions: i32[3] = [0,1,-1];
        for cond in conditions {
            let out = wrt::invoke_handle(eng,s,select,[i(cond)]);
            require(result(s,out) == i(if cond == 0 { 9 } else { 7 }),"typed select");
        }
        let cross = load(eng,s,"exceptions/cross_call");
        let caught = wrt::invoke_handle(eng,s,func(s,cross,"f"),EMPTY);
        require(result(s,caught) == i(42),"cross-call unwind");
        let guest = load(eng,s,"suspension",2);
        let suspended = wrt::invoke_handle(eng,s,func(s,guest,"run"),EMPTY);
        require(suspended.kind == wrt::OutcomeKind.Suspended && suspended.results_len == 1
            && s.last_results[suspended.results_start] == i(7),"payload before collection");
        let _,ec = wrt::store_collect(s);
        expect(ec);
        let resumed = wrt::invoke_handle(eng,s,func(s,guest,"resume"),[wtype::val_ref(suspended.continuation)]);
        require(result(s,resumed) == i(9),"resume after collection");
    }
    print("p023 branch table, typed select, exceptions, suspension and fuel");
}

// p017 deliberately gives both engines a module at index zero. Checking
// the Store against its own Engine alone cannot distinguish the modules.
fn module_ownership() {
    var p = wdec::Module {};
    var q = wdec::Module {};
    var first = wrt::Engine {pool: p,..};
    var second = wrt::Engine {pool: q,..};
    expect(wrt::engine_init(first,wtype::config_default()));
    expect(wrt::engine_init(second,wtype::config_default()));
    fn compile(eng: wrt::Engine&) -> wrt::ModuleHandle {
        let m,e = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,6,1,96,1,127,1,127,3,2,1,0,
            7,7,1,3,'r','u','n',0,0,10,9,1,7,0,32,0,65,1,106,11]);
        expect(e);
        return m;
    }
    let copy = compile(first);
    let sibling = compile(second);
    require(copy.index == sibling.index,"same module slot");
    var s = wrt::Store {};
    wrt::store_init(s,second);
    let _,link = wrt::instantiate_module(second,s,copy);
    require(link.kind == wtype::ErrorKind.Link && link.msg == "engine mismatch","foreign module");
    let _,start = wrt::instantiate_module_with_host(second,s,copy) { k,id =>
        let _ = k;
        let _ = id;
        wtype::err_ok()
    };
    require(start.kind == wtype::ErrorKind.Link,"foreign module with host");
    let _,host = wrt::store_create_module_host_func(second,s,copy,0,1,1);
    require(host.kind == wtype::ErrorKind.Host && host.msg == "module belongs to another engine","foreign signature");
    let _,layout = wrt::gc_layout(second,copy,0);
    require(layout.kind == wtype::ErrorKind.Host && layout.msg == "module belongs to another engine","foreign layout");
    let _,tag = wrt::store_create_module_tag(second,s,copy,0);
    require(tag.kind == wtype::ErrorKind.Host && s.tags.len == 0,"foreign tag");
    require(s.instances.len == 0 && s.funcs.len == 0,"foreign module untouched");
    let _,own = wrt::instantiate_module(second,s,sibling);
    expect(own);
    for j in 2 {
        var local = wrt::Store {};
        wrt::store_init(local,first);
        let inst,e = wrt::instantiate_module(first,local,copy);
        expect(e);
        let out = wrt::invoke_handle(first,local,func(local,inst,"run"),[i(41)]);
        require(result(local,out) == i(42),"module copy");
    }
    print("p017 shared module ownership and foreign engine rejection");
}

fn verify_image(s: const wrt::Store&, inst: i64, first: u8, second: u8) {
    var image: u8[>..] = [];
    expect(wrt::store_read_memory(s,item(s,inst,"memory"),0,65536,image));
    assert(image.len == 65536);
    for b,j in image {
        if j == 0 { assert(b == first); }
        else if j == 4 { assert(b == second); }
        else { assert(b == 0); }
    }
}

fn expect_live(s: wrt::Store&, count: i64) {
    let stats,e = wrt::store_collect(s);
    expect(e);
    require(stats.live == count,"heap reachability");
}

// p022 keeps the guest's sole live object in a local while the host
// collects on either side of a nested invocation.
fn integrated_host(no_heap: bool) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = wtype::config_all_phase3();
    if no_heap { cfg.limits.max_gc_bytes = 0; }
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    if !no_heap {
        let ex = load(eng,s,"exceptions/cross_call");
        let caught = wrt::invoke_handle(eng,s,func(s,ex,"f"),EMPTY);
        require(result(s,caught) == i(42),"exception across call");
    }
    fn setup(store: wrt::Store&) -> i64 {
        let none: wtype::ValType[0] = [];
        expect(wrt::store_add_host_func(eng,store,"host","collect",1,1,none,none));
        return load(eng,store,"performance/bench_wasm/integration/host_reentry");
    }
    let inst = setup(s);
    let phase = item(s,inst,"phase");
    let nested = func(s,inst,"nested");
    var calls: i64 = 0;
    let out = wrt::invoke_handle_with_outcome(eng,s,func(s,inst,"run"),EMPTY) { k,id =>
        assert(k == 1 && id == 1);
        calls += 1;
        expect_live(s,1);
        let n = wrt::invoke_handle(eng,s,nested,EMPTY);
        require(result(s,n) == i(19),"nested result");
        expect_live(s,1);
        wrt::stack_result(wtype::err_ok())
    };
    if no_heap {
        require(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "guest heap byte budget exceeded",out.err.msg);
        require(calls == 0 && s.gc_bytes == 0,"no host effects before allocation");
        let initial,e = wrt::store_get_global(s,phase);
        expect(e);
        require(initial == i(0),"initial phase");
        verify_image(s,inst,0,0);
        expect_live(s,0);
        let n = wrt::invoke_handle(eng,s,nested,EMPTY);
        require(result(s,n) == i(19),"post-limit recovery");
    } else {
        require(result(s,out) == i(77) && calls == 1,"outer root");
        verify_image(s,inst,11,19);
        expect_live(s,0);
        let made = wrt::invoke_handle(eng,s,func(s,inst,"make"),EMPTY);
        let obj = result(s,made);
        let get = func(s,inst,"get");
        let read = wrt::invoke_handle(eng,s,get,[obj]);
        require(result(s,read) == i(77),"live object");
        var other = wrt::Store {};
        wrt::store_init(other,eng);
        let j = setup(other);
        let foreign = wrt::invoke_handle(eng,other,func(other,j,"get"),[obj]);
        require(foreign.err.kind == wtype::ErrorKind.Host,"foreign object");
        wrt::release_published(s,[obj]);
        expect_live(s,0);
        require(wrt::invoke_handle(eng,s,get,[obj]).err.kind == wtype::ErrorKind.Host,"stale object");
    }
    let final,e = wrt::store_get_global(s,phase);
    expect(e);
    require(final == i(2),"nested phase");
}

fn table_targets() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let file = "performance/bench_wasm/integration/table_targets";
    let inst = load(eng,s,file);
    let table = item(s,inst,"table");
    let run = func(s,inst,"run");
    for j in 3 {
        let target = func(s,inst,if j == 1 { "b" } else { "a" });
        let value = wtype::val_ref(wrt::store_func_ref(s,target.addr));
        expect(wrt::store_write_table(eng,s,table,0,value));
        let out = wrt::invoke_handle(eng,s,run,EMPTY);
        require(result(s,out) == i(if j == 1 { 29 } else { 17 }),"indirect target");
        let actual,e = wrt::store_read_table(s,table,0);
        expect(e);
        let next,en = wrt::store_read_table(s,table,1);
        expect(en);
        require(actual == value && next.ref_val.kind == wtype::RefKind.Null,"table contents");
    }
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    let other_inst = load(eng,other,file);
    let b = func(other,other_inst,"b");
    let ref = wtype::val_ref(wrt::store_func_ref(other,b.addr));
    require(wrt::store_write_table(eng,s,table,0,ref).kind == wtype::ErrorKind.Host,"foreign table entry");
    require(wrt::invoke_handle(eng,s,b,EMPTY).err.kind == wtype::ErrorKind.Host,"foreign target");
    let out = wrt::invoke_handle(eng,s,run,EMPTY);
    require(result(s,out) == i(17),"old target intact");
}

fn suspension_limit() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_continuation_bytes = 0;
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = load(eng,s,"suspension",2);
    let out = wrt::invoke_handle(eng,s,func(s,inst,"run"),EMPTY);
    require(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "continuation byte budget",out.err.msg);
    require(wrt::continuation_bytes(s) == 0,"failed capture");
    expect_live(s,0);
    require(s.gc_bytes == 0,"failed capture retained heap");
}

fn main() {
    module_ownership();
    inspect_modules();
    shared_payload();
    integrated_host(false);
    integrated_host(true);
    table_targets();
    suspension_limit();
    print("p022 reentry, heap and continuation limits, table and GC references");
    borrowed_inputs();
    instruction_boundaries();
    core();
    grow_atomic();
    fused_pairs();
    exception_case("exceptions/cross_call",wrt::OutcomeKind.Returned);
    exception_case("exceptions/rethrow",wrt::OutcomeKind.Returned);
    exception_case("exceptions/uncaught",wrt::OutcomeKind.Exception);
    exception_case("exceptions/trap",wrt::OutcomeKind.Error);
    exception_case("exceptions/null",wrt::OutcomeKind.Error);
    host_throw();
    print("exceptions t122 through t126");
    caught_reference();
    failed_start();
}

fn inspect_modules() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    fn compile(raw: const u8[:]) -> wrt::ModuleHandle {
        let m,e = wrt::engine_compile_module(eng,raw);
        expect(e);
        return m;
    }
    // A prior body shifts all of the pooled instruction indices.
    let plain = compile([0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,10,4,1,2,0,11]);
    let declarations = compile([0,97,115,109,1,0,0,0,1,9,2,96,0,0,96,1,127,1,126,
        2,20,3,1,'h',1,'x',0,1,1,'h',1,'m',2,0,0,1,'j',1,'y',32,0,
        7,9,2,1,'z',0,1,1,'a',2,0]);
    var hint: u8[>..] = [0,32,25];
    hint.append("metadata.code.branch_hint");
    hint.append([1,1,1,3,1,1]);
    let prefix: u8[>..] = [0,97,115,109,1,0,0,0,1,5,1,96,0,1,127,2,7,1,1,'h',1,'f',0,0,3,2,1,0];
    let code: u8[>..] = [10,14,1,12,0,65,1,4,127,65,7,5,65,9,11,11];
    var raw: u8[>..] = [];
    raw.append(prefix);
    raw.append(hint);
    raw.append(code);
    let valid = compile(raw);
    raw.append(hint);
    let duplicate = compile(raw);
    raw.clear();
    raw.append(prefix);
    raw.append(code);
    raw.append(hint);
    let late = compile(raw);
    var out = wdec::BranchHints {};
    expect(wrt::module_branch_hints(eng,duplicate,out));
    require(out.ignored_sections == 2 && out.diag_bytes == "duplicate branch hint sections ignored","duplicate");
    expect(wrt::module_branch_hints(eng,valid,out));
    require(out.hints.len == 1 && out.ignored_sections == 0 && out.diag_bytes.len == 0,"valid hint");
    let h = out.hints[0];
    require(h.likely && h.function == 1 && h.instruction_offset == 3
        && h.absolute_offset == prefix.len + hint.len + 7,"hint target");
    expect(wrt::module_branch_hints(eng,late,out));
    require(out.hints.len == 0 && out.ignored_sections == 1 && out.diag_starts.len == 1,"late");
    expect(wrt::module_branch_hints(eng,plain,out));
    require(out.hints.len == 0 && out.ignored_sections == 0 && out.diag_starts.len == 0,"no hints");

    var names: u8[>..] = [];
    let ex = wrt::module_exports(eng,declarations) { name,kind,idx =>
        names.append(name);
        if name == "z" { require(kind == wtype::ExternalKind.Func && idx == 1,"function index"); }
        else { require(kind == wtype::ExternalKind.Memory && idx == 0,"memory index"); }
    };
    expect(ex);
    require(names == "za","exports in source order");
    names.clear();
    let imports = wrt::module_function_imports(eng,declarations) { ns,name,idx,params,results =>
        names.append(ns);
        names.append(name);
        if idx == 1 {
            require(params.len == 1 && params[0] == wtype::vt_i32()
                && results.len == 1 && results[0] == wtype::vt_i64(),"function import");
        } else {
            require(idx == 0 && params.len == 0 && results.len == 0,"exact function import");
        }
    };
    expect(imports);
    require(names == "hxjy","function imports in source order");

    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let locals = compile([0,97,115,109,1,0,0,0,1,5,1,96,1,126,0,3,2,1,0,4,5,1,112,1,1,4,
        13,3,1,0,0,6,6,1,127,1,65,0,11,7,17,4,1,'t',1,0,1,'g',3,0,1,'e',4,0,1,'f',0,0,10,4,1,2,0,11]);
    let inst,e = wrt::instantiate_module(eng,s,locals);
    expect(e);
    let f,ef = wrt::store_instance_function(s,inst,0);
    expect(ef);
    require(f == func(s,inst,"f"),"instance function");
    let _,bad = wrt::store_instance_function(s,inst,1);
    require(bad.kind == wtype::ErrorKind.Host && bad.msg == "function index out of bounds","function index");
    var count: i64 = 0;
    let ee = wrt::store_instance_exports(s,inst) { name,v =>
        require(v == item(s,inst,name),"export identity");
        count += 1;
    };
    expect(ee);
    require(count == 4,"instance export count");
    var ty = wrt::ExternalType {};
    expect(wrt::store_external_type(eng,s,item(s,inst,"e"),ty));
    require(ty.kind == wtype::ExternalKind.Tag && ty.params.len == 1 && ty.params[0] == wtype::vt_i64(),"tag type");
    expect(wrt::store_external_type(eng,s,item(s,inst,"f"),ty));
    require(ty.kind == wtype::ExternalKind.Func && ty.params.len == 1 && ty.params[0] == wtype::vt_i64(),"func type");
    expect(wrt::store_external_type(eng,s,item(s,inst,"g"),ty));
    require(ty.global_type.mutable && ty.global_type.value == wtype::vt_i32(),"global type");
    let t = item(s,inst,"t");
    expect(wrt::store_external_type(eng,s,t,ty));
    require(ty.table.limits.min == 1,"table start");
    let _,ok = wrt::table_grow(s,t.addr,2,wtype::ref_null(ty.table.element.heap));
    require(ok,"table growth");
    expect(wrt::store_external_type(eng,s,t,ty));
    require(ty.table.limits.min == 3 && ty.table.limits.max == 4,"live table");
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    require(wrt::store_external_type(eng,other,t,ty).kind == wtype::ErrorKind.Host,"foreign external");
    let host,eh = wrt::store_create_tag(s,[wtype::vt_i64()],[wtype::vt_i32()]);
    expect(eh);
    expect(wrt::store_external_type(eng,s,host,ty));
    require(ty.params.len == 1 && ty.params[0] == wtype::vt_i64()
        && ty.results.len == 1 && ty.results[0] == wtype::vt_i32(),"host tag");
    print("module declarations, pooled branch hints and live external types");
}

// p017_large_clone_shares_all_payload_storage and
// p017_defined_host_type_context_survives_module_drop.
fn shared_payload() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    fn create() -> u32,wtype::Value {
        let m,e = wrt::engine_compile_module(eng,[0,97,115,109,1,0,0,0,1,8,2,95,0,96,1,99,0,0]);
        expect(e);
        let f,ef = wrt::store_create_module_host_func(eng,s,m,1,1,2);
        expect(ef);
        let r,er = wrt::gc_alloc_struct(eng,s,m.index,0,EMPTY,false,wtype::RefVal {});
        expect(er);
        return f,wtype::val_ref(r);
    }
    let f,v = create();
    // synthetic_large_wasm(1_000), with 16 mul/xor pairs per function.
    var raw: u8[>..] = [0,97,115,109,1,0,0,0,1,7,1,96,2,127,127,1,127,3,234,7,232,7];
    raw.resize(raw.len + 1000,0);
    raw.append([7,7,1,3,'r','u','n',0,0,10,138,149,6,232,7]);
    for _ in 1000 {
        raw.append([100,0,32,0]);
        for _ in 16 { raw.append([32,1,108,32,0,115]); }
        raw.push(11);
    }
    let original,ec = wrt::engine_compile_module(eng,raw);
    expect(ec);
    let copy = original;
    let size,es = wrt::module_source_bytes(eng,copy);
    expect(es);
    require(size == raw.len,"shared source");
    let a,ea = wrt::module_lowered_control_bytes(eng,original);
    let b,eb = wrt::module_lowered_control_bytes(eng,copy);
    expect(ea);
    expect(eb);
    require(a == 0 && b == 0 && pool.bodies.len == 1000 && eng.modules.len == 2,"shared payload");
    let inst,ei = wrt::instantiate_module(eng,s,copy);
    expect(ei);
    let last,el = wrt::store_instance_function(s,inst,999);
    expect(el);
    let out = wrt::invoke_handle(eng,s,last,[i(42),i(0)]);
    require(result(s,out) == i(42),"unexported function");
    var ty = wrt::ExternalType {};
    expect(wrt::store_external_type(eng,s,wrt::handle(s,wtype::ExternalKind.Func,f),ty));
    require(ty.params.len == 1 && ty.params[0].ref_type.heap.kind == wtype::HeapKind.Defined,"retained host type");
    let ret = wrt::invoke_func_with_host(eng,s,f,[v]) { kind,id =>
        require(kind == 1 && id == 2 && s.stack.pop() == v,"retained host argument");
        wtype::err_ok()
    };
    expect(ret.err);
    require(ret.kind == wrt::OutcomeKind.Returned && ret.results_len == 0,"retained host result");
    print("p017 shared 1000-function payload and retained host signature");
}
