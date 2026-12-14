// Rust wtime-runtime src/typed.rs, tests/typed_api.rs and default policy tests.
// scripts/check_typed.py verifies the Wasm inputs against the original sources.
import std;
import os;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.typed;
import runtime.engine;
import runtime.store;
import runtime.host;
import runtime.exec;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("typed: ",label); exit(1); }
}

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print("typed: ",e.kind," ",e.msg); exit(1); }
}

fn load(eng: wrt::Engine&, label: const u8[:], directory: const u8[:] = "typed") -> wrt::ModuleHandle {
    let argv = args();
    var path: u8[>..] = [];
    format(path,argv[1],"/",directory,"/",label,".wasm");
    var bytes: u8[>..] = [];
    check(read_file(path,bytes),label);
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    return m;
}

fn instance(eng: wrt::Engine&, s: wrt::Store&, label: const u8[:], directory: const u8[:] = "typed") -> i64 {
    let m = load(eng,label,directory);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    return inst;
}

type Mixed = wrt::Pair<i32,i64>;

fn signatures() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = instance(eng,s,"mixed");
    let f,e = wrt::exported_typed_func<Mixed,f64>(eng,s,inst,"f");
    expect(e);
    let result,er = wrt::call_typed(eng,s,f,Mixed { 1,2 });
    expect(er);
    check(result == 1.0,"guest result");
    let _,p = wrt::exported_typed_func<Two,f64>(eng,s,inst,"f");
    check(p.msg == "typed function signature mismatch: expected ([I32, I32]) -> [F64], got ([I32, I64]) -> [F64]","signature error text");
    let _,r = wrt::exported_typed_func<Mixed,i32>(eng,s,inst,"f");
    let _,n = wrt::exported_typed_func<i32,f64>(eng,s,inst,"f");
    check(p.kind == wtype::ErrorKind.Host && r.kind == p.kind && n.kind == p.kind,"signature mismatches");
    let _,missing = wrt::exported_typed_func<Mixed,f64>(eng,s,inst,"missing");
    let mem = instance(eng,s,"memory");
    let _,bad = wrt::exported_typed_func<wrt::Unit,wrt::Unit>(eng,s,mem,"mem");
    check(missing.kind == wtype::ErrorKind.Link && bad.kind == missing.kind,"export errors");
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    let _ = instance(eng,other,"mixed");
    let _,foreign = wrt::typed_func<Mixed,f64>(eng,other,f.func);
    let _,call = wrt::call_typed(eng,other,f,Mixed {1,2});
    check(foreign.kind == wtype::ErrorKind.Host && call.kind == foreign.kind,"foreign store");
    var stale = f;
    stale.func.generation += 1;
    let _,expired = wrt::call_typed(eng,s,stale,Mixed {1,2});
    check(expired.kind == wtype::ErrorKind.Host,"stale function");
}

type Two = wrt::Pair<i32,i32>;

fn registration() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var pool2 = wdec::Module {};
    var other = wrt::Engine { pool: pool2, .. };
    expect(wrt::engine_init(other,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let _,cross = wrt::register_typed_host_func<i32,i32>(other,s,"env","f");
    check(cross.kind == wtype::ErrorKind.Link && s.funcs.len == 0,"cross engine");
    let host,eh = wrt::register_typed_host_func<Two,i32>(eng,s,"env","f");
    expect(eh);
    let _,dup = wrt::register_typed_host_func<i32,i32>(eng,s,"env","f");
    check(dup.kind == wtype::ErrorKind.Link && s.funcs.len == 1,"duplicate");
    let add,ea = wrt::typed_func<Two,i32>(eng,s,host.fn_handle.func);
    expect(ea);
    let sum,es = wrt::call_typed_with_host(eng,s,add,Two {20,22}) { k,id =>
        let e = wrt::reply_typed(s,host,k,id) { x => wrt::typed_ok(x.a+x.b) };
        wrt::stack_result(e)
    };
    expect(es);
    check(sum == 42,"add");
}

fn outcomes() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = 5;
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    fn run(label: const u8[:]) -> wtype::Error {
        let inst = instance(eng,s,label);
        let f,e = wrt::exported_typed_func<wrt::Unit,wrt::Unit>(eng,s,inst,"f");
        expect(e);
        let _,err = wrt::call_typed(eng,s,f,wrt::Unit {});
        return err;
    }
    let trap = run("trap");
    check(trap.kind == wtype::ErrorKind.Trap && trap.trap_code == wtype::TrapCode.Unreachable,"trap code");
    check(run("loop").kind == wtype::ErrorKind.ResourceLimit,"fuel");
    let empty: wtype::ValType[0] = [];
    let tag,et = wrt::store_create_tag(s,empty,empty);
    expect(et);
    let host,eh = wrt::wrap_host_func<wrt::Unit,wrt::Unit>(eng,s);
    expect(eh);
    let _,error = wrt::call_typed_with_host(eng,s,host.fn_handle,wrt::Unit {}) { k,id =>
        let _ = k;
        let _ = id;
        let payload: wtype::Value[0] = [];
        let ex,ee = wrt::store_create_exception(eng,s,tag,payload);
        expect(ee);
        wrt::RunOutcome { kind: wrt::OutcomeKind.Exception,exception: ex, .. }
    };
    check(error.kind == wtype::ErrorKind.Host && starts_with(error.msg,"uncaught WebAssembly"),"uncaught exception");
    let suspender = instance(eng,s,"unhandled","continuations");
    let suspend,es = wrt::exported_typed_func<wrt::Unit,i32>(eng,s,suspender,"run");
    expect(es);
    let _,suspended = wrt::call_typed(eng,s,suspend,wrt::Unit {});
    check(suspended.kind == wtype::ErrorKind.Host && starts_with(suspended.msg,"unhandled WebAssembly"),"suspension");
}

root struct State {
    log: i32[>..] = [],
    accum: i32 = 0,
    double: wrt::TypedFunc<i32,i32> = wrt::TypedFunc<i32,i32> {},
}

fn reentry() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var state = State {};
    var ctx = wrt::TypedStore<State> { store: s,data: state, .. };
    wrt::attach_typed(ctx);
    let push,ep = wrt::register_typed_host_func<i32,i32>(eng,s,"env","push",ctx.session);
    expect(ep);
    let reenter,er = wrt::register_typed_host_func<i32,i32>(eng,s,"env","reenter",ctx.session);
    expect(er);
    fn host(k: u32,id: u32) -> wtype::Error {
        if id == push.fn_handle.func.addr {
            return wrt::reply_stateful(ctx,push,k,id) { x =>
                ctx.data.log.push(x);
                ctx.data.accum += x;
                wrt::typed_ok(ctx.data.accum)
            };
        }
        return wrt::reply_stateful(ctx,reenter,k,id) { x =>
            ctx.data.log.push(x);
            let y,e = wrt::call_typed(eng,ctx.store,ctx.data.double,x);
            expect(e);
            ctx.data.accum += y;
            wrt::typed_ok(ctx.data.accum)
        };
    }
    let m = load(eng,"run");
    let inst,ei = wrt::instantiate_module_with_host(eng,s,m,host);
    expect(ei);
    check(state.accum == 10 && state.log.len == 1 && state.log[0] == 10,"start");
    let double,ed = wrt::exported_typed_func<i32,i32>(eng,s,inst,"double");
    expect(ed);
    ctx.data.double = double;
    let run,ef = wrt::exported_typed_func<i32,i32>(eng,s,inst,"run");
    expect(ef);
    let y,e = wrt::call_typed_with_host(eng,s,run,16 as i32) { k,id => wrt::stack_result(host(k,id)) };
    expect(e);
    check(y == 42 && state.accum == 42 && state.log.len == 2 && state.log[1] == 16,"reentry");
    ctx.data.accum += 8;
    wrt::detach_typed(ctx);
    let _,detached = wrt::call_typed_with_host(eng,s,push.fn_handle,1 as i32) { k,id => wrt::stack_result(host(k,id)) };
    check(detached.kind == wtype::ErrorKind.Host && state.accum == 50 && state.log.len == 2,"detached");
    var wrong: i32 = 0;
    var next = wrt::TypedStore<i32> { store: s,data: wrong, .. };
    wrt::attach_typed(next);
    let _,bad = wrt::call_typed_with_host(eng,s,push.fn_handle,1 as i32) { k,id =>
        let e2 = wrt::reply_stateful(next,push,k,id) { x => next.data += x; wrt::typed_ok(x) };
        wrt::stack_result(e2)
    };
    check(bad.kind == wtype::ErrorKind.Host && wrong == 0,"wrong state");
}

type Single = wrt::Pair<i32,wrt::Unit>;
type Head = wrt::Pair<wrt::Pair<i32,u32>,wrt::Pair<i64,u64>>;
type Tail = wrt::Pair<wrt::Pair<f32,f64>,wrt::Pair<wrt::V128,i32>>;
type Eight = wrt::Pair<Head,Tail>;
type RevHead = wrt::Pair<wrt::Pair<i32,wrt::V128>,wrt::Pair<f64,f32>>;
type RevTail = wrt::Pair<wrt::Pair<u64,i64>,wrt::Pair<u32,i32>>;
type Reverse = wrt::Pair<RevHead,RevTail>;
type Swapped = wrt::Pair<i64,i32>;

fn roundtrip<P,R,H>(eng: wrt::Engine&, s: wrt::Store&, params: P, expected: R) {
    let host,e = wrt::wrap_host_func<P,R>(eng,s);
    expect(e);
    let f,ef = wrt::typed_func<P,R>(eng,s,host.fn_handle.func);
    expect(ef);
    check(f == host.fn_handle,"typed handle");
    let value,ev = wrt::call_typed_host(eng,s,host,params) { x => wrt::typed_ok(H(x)) };
    expect(ev);
    // Compare bits, including signed zeros and NaN payloads.
    check(wrt::typed_values(value).slots == wrt::typed_values(expected).slots,"roundtrip");
}

fn scalars() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    roundtrip(eng,s,wrt::Unit {},wrt::Unit {}) { x => x }
    roundtrip(eng,s,-7 as i32,-21 as i32) { x => x*3 }
    roundtrip(eng,s,0xffffffff as u32,0 as u32) { x => x+1 }
    roundtrip(eng,s,0x1234 as i64,0x4761 as i64) { x => x ^ 0x5555 }
    let bits: u64 = 0x0102030405060708;
    roundtrip(eng,s,bits,0x8101820283038400 as u64) { x => (x<<7) | (x>>57) }
    let single: u32[3] = [0x80000000,0x7f800000,0x7fc12345];
    for b in single {
        let v = binary::f32_of_bits(b);
        roundtrip(eng,s,v,v) { x => x }
    }
    let double: u64[3] = [0x8000000000000000,0x7ff0000000000000,0x7ff800000000abcd];
    for b in double {
        let v = binary::f64_of_bits(b);
        roundtrip(eng,s,v,v) { x => x }
    }
    let lane = wrt::V128 { 0xfedcba9876543210,0x0123456789abcdef };
    roundtrip(eng,s,lane,wrt::V128 {lane.lo+1,lane.hi}) { x => wrt::V128 {x.lo+1,x.hi} }
    roundtrip(eng,s,Single {9,wrt::Unit {}},Single {10,wrt::Unit {}}) { x => Single {x.a+1,x.b} }
    roundtrip(eng,s,Mixed {1,2},Swapped {2,1}) { x => Swapped {x.b,x.a} }
    let input = Eight { Head {wrt::Pair<i32,u32> {-1,2},wrt::Pair<i64,u64> {-3,4}},
        Tail {wrt::Pair<f32,f64> {5.5,6.25},wrt::Pair<wrt::V128,i32> {lane,8}} };
    let expected = Reverse { RevHead {wrt::Pair<i32,wrt::V128> {8,lane},wrt::Pair<f64,f32> {6.25,5.5}},
        RevTail {wrt::Pair<u64,i64> {4,-3},wrt::Pair<u32,i32> {2,-1}} };
    roundtrip(eng,s,input,expected) { x =>
        Reverse { RevHead {wrt::Pair<i32,wrt::V128> {x.b.b.b,x.b.b.a},wrt::Pair<f64,f32> {x.b.a.b,x.b.a.a}},
            RevTail {wrt::Pair<u64,i64> {x.a.b.b,x.a.b.a},wrt::Pair<u32,i32> {x.a.a.b,x.a.a.a}} }
    }
    let _,too_wide = wrt::wrap_host_func<wrt::Pair<Eight,i32>,i32>(eng,s);
    check(too_wide.kind == wtype::ErrorKind.Host,"too many slots");
}

fn consumer() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let host,eh = wrt::register_typed_host_func<Mixed,Swapped>(eng,s,"host","scale");
    expect(eh);
    fn scale(k: u32,id: u32) -> wrt::RunOutcome {
        let e = wrt::reply_typed(s,host,k,id) { x => wrt::typed_ok(Swapped {x.b*(x.a as i64),x.a+1}) };
        return wrt::stack_result(e);
    }
    let v,e = wrt::call_typed_with_host(eng,s,host.fn_handle,Mixed {3,10},scale);
    expect(e);
    check(v == Swapped {30,4},"direct scale");
    let inst = instance(eng,s,"calc");
    let calc,ec = wrt::exported_typed_func<Mixed,Swapped>(eng,s,inst,"calc");
    expect(ec);
    let y,ey = wrt::call_typed_with_host(eng,s,calc,Mixed {6,7},scale);
    expect(ey);
    check(y == Swapped {42,7},"guest scale");
    let id8,ef = wrt::exported_typed_func<Eight,Eight>(eng,s,inst,"id8");
    expect(ef);
    let lane = wrt::V128 { 0x0123456789abcdef,0xdeadbeefcafebabe };
    let input = Eight { Head {wrt::Pair<i32,u32> {-5,99},wrt::Pair<i64,u64> {-1234,9876}},
        Tail {wrt::Pair<f32,f64> {1.5,-2.25},wrt::Pair<wrt::V128,i32> {lane,77}} };
    let out,ei = wrt::call_typed(eng,s,id8,input);
    expect(ei);
    check(out == input,"id8");
    var types: wtype::ValType[..8] = [];
    check(wrt::typed_types<wrt::Unit>(types) && types.len == 0,"unit metadata");
    check(wrt::typed_types<wrt::V128>(types) && types.len == 1 && types[0].kind == wtype::ValKind.V128,"V128 metadata");
}

root struct Log {
    memory: wrt::HostHandle = wrt::HostHandle {},
    calls: i64 = 0,
    message: u8[>..] = [],
}

type Buffer = wrt::Pair<u32,u32>;

fn caller_memory() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var log = Log {};
    var ctx = wrt::TypedStore<Log> { store: s,data: log, .. };
    wrt::attach_typed(ctx);
    let host,eh = wrt::register_typed_host_func<Buffer,i32>(eng,s,"env","log",ctx.session);
    expect(eh);
    let inst = instance(eng,s,"greet");
    let mem,found = wrt::store_instance_export(s,inst,"memory");
    check(found && mem.kind == wtype::ExternalKind.Memory,"memory");
    let greet,eg = wrt::exported_typed_func<wrt::Unit,i32>(eng,s,inst,"greet");
    expect(eg);
    fn record(p: Buffer) -> wrt::TypedReply<i32> {
        if ctx.data.memory.store == 0 {
            return wrt::typed_error<i32>(wtype::err_new(wtype::ErrorKind.Host,"memory not bound"));
        }
        let read = wrt::store_read_memory(ctx.store,ctx.data.memory,p.a,p.b,ctx.data.message);
        if !wtype::err_is_ok(read) { return wrt::typed_error<i32>(read); }
        ctx.data.calls += 1;
        return wrt::typed_ok(p.b as i32);
    }
    fn dispatch(k: u32,id: u32) -> wrt::RunOutcome {
        return wrt::stack_result(wrt::reply_stateful(ctx,host,k,id,record));
    }
    let _,unbound = wrt::call_typed_with_host(eng,s,greet,wrt::Unit {},dispatch);
    check(unbound.kind == wtype::ErrorKind.Host && unbound.msg == "memory not bound","callback error");
    ctx.data.memory = wrt::handle(s,mem.kind,mem.addr);
    let n,en = wrt::call_typed_with_host(eng,s,greet,wrt::Unit {},dispatch);
    expect(en);
    wrt::detach_typed(ctx);
    check(n == 5 && log.message == "hello" && log.calls == 1,"typed memory callback");
}

fn stateful_add() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,wtype::config_all_phase3()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var count: u32 = 0;
    var ctx = wrt::TypedStore<u32> { store: s,data: count, .. };
    wrt::attach_typed(ctx);
    let host,eh = wrt::register_typed_host_func<Two,i32>(eng,s,"env","add",ctx.session);
    expect(eh);
    let inst = instance(eng,s,"add");
    let run,ef = wrt::exported_typed_func<Two,i32>(eng,s,inst,"run");
    expect(ef);
    let n,en = wrt::call_typed_with_host(eng,s,run,Two {19,23}) { k,id =>
        let e = wrt::reply_stateful(ctx,host,k,id) { x =>
            ctx.data += 1;
            wrt::typed_ok(x.a+x.b)
        };
        wrt::stack_result(e)
    };
    expect(en);
    check(n == 42 && count == 1,"stateful addition");
}

// tests/performance/p016.rs and p036.rs exercise the policy and exact
// fuel boundary in a default build. No timing assertion is involved.
fn policy_cases() {
    let policies: wrt::ExecutionPolicy[7] = [wrt::ExecutionPolicy.Decoded,wrt::ExecutionPolicy.Portable,
        wrt::ExecutionPolicy.Reference,wrt::ExecutionPolicy.Compact,wrt::ExecutionPolicy.Register,
        wrt::ExecutionPolicy.Experimental,wrt::ExecutionPolicy.Native];
    for policy in policies {
        var pool = wdec::Module {};
        var eng = wrt::Engine { pool: pool, .. };
        let e = wrt::engine_init_with_policy(eng,wtype::config_default(),policy);
        if policy != wrt::ExecutionPolicy.Decoded && policy != wrt::ExecutionPolicy.Portable {
            check(e.kind == wtype::ErrorKind.DisabledFeature && starts_with(e.msg,"unavailable execution policy: ")
                && eng.engine_id == 0,"unavailable policy");
            continue;
        }
        expect(e);
        check(wrt::execution_policy(eng) == wrt::ExecutionPolicy.Decoded,"resolved policy");
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let inst = instance(eng,s,"increment");
        let run,ef = wrt::exported_typed_func<i32,i32>(eng,s,inst,"run");
        expect(ef);
        let y,ey = wrt::call_typed(eng,s,run,5 as i32);
        expect(ey);
        check(y == 6,"increment");
        let overflow,eo = wrt::call_typed(eng,s,run,2147483647 as i32);
        expect(eo);
        check(overflow == -2147483648,"increment wraps");
    }
    // The Rust reference and decoded policies both charge the final end.
    for fuel in 3..5 {
        var cfg = wtype::config_default();
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = fuel as u64;
        var pool = wdec::Module {};
        var eng = wrt::Engine { pool: pool, .. };
        expect(wrt::engine_init(eng,cfg));
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let inst = instance(eng,s,"increment");
        let run,ef = wrt::exported_typed_func<i32,i32>(eng,s,inst,"run");
        expect(ef);
        let y,e = wrt::call_typed(eng,s,run,5 as i32);
        if fuel == 3 {
            check(e.kind == wtype::ErrorKind.ResourceLimit && e.msg == "fuel exhausted","p016 fuel");
        } else { expect(e); check(y == 6,"p016 exact fuel"); }
    }
    let budgets: u64[4] = [0,1,20001,20002];
    for budget in budgets {
        var cfg = wtype::config_default();
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = budget;
        let y,e = policy_run(cfg,"long_metadata");
        if budget == 20002 { expect(e); check(y == 7,"exact fuel"); }
        else { check(e.kind == wtype::ErrorKind.ResourceLimit,"insufficient fuel"); }
    }
    var wide = wtype::config_default();
    wide.limits.max_locals = 70001;
    let value,ev = policy_run(wide,"wide_local");
    expect(ev);
    check(value == 42,"wide local");
}

fn policy_run(cfg: wtype::Config, label: const u8[:]) -> i32,wtype::Error {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    expect(wrt::engine_init(eng,cfg));
    check(wrt::execution_policy(eng) == wrt::ExecutionPolicy.Decoded,"default policy");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = instance(eng,s,label);
    let run,ef = wrt::exported_typed_func<wrt::Unit,i32>(eng,s,inst,"run");
    expect(ef);
    return wrt::call_typed(eng,s,run,wrt::Unit {});
}

fn enum_cases() {
    let trap = wtype::err_trap(wtype::TrapCode.Unreachable,"unreachable");
    let err = wtype::err_in_context(trap,wtype::ErrorContext.Function,0);
    let unreachable = match err.trap_code { Unreachable => true, _ => false };
    let idx = match err.context { Function => err.context_index, _ => 0xffffffff };
    let decoded = match wrt::ExecutionPolicy.Decoded { Decoded => true, Portable => false, _ => false };
    check(unreachable && idx == 0 && decoded,"enum patterns");
}

fn main() {
    signatures();
    registration();
    outcomes();
    reentry();
    scalars();
    consumer();
    caller_memory();
    stateful_add();
    policy_cases();
    enum_cases();
    print("typed API passed");
}
