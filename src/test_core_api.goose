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
import runtime.host;
import runtime.gc;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed: ",label); exit(1); }
}

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn load(eng: wrt::Engine&, s: wrt::Store&, label: const u8[:]) -> i64 {
    let argv = args();
    var path: u8[>..] = [];
    format(path,argv[1],"/",label,".wasm");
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
    require(run("grow",1) == i(4),"grow by one byte");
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

fn main() {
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
