// Print the same bounded diagnostic record as scripts/check_cursors.py.
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.invoke;
import runtime.exec;
import runtime.gc;
import runtime.host;
import runtime.cursor;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn number(index: i64) -> i64 {
    let n,ok = parse_int(args()[index]);
    assert(ok);
    return n;
}

fn load(eng: wrt::Engine&, s: wrt::Store&, file: const u8[:]) -> i64 {
    var buf: u8[>..] = [];
    assert(read_file(file,buf));
    let m,ec = wrt::engine_compile_module(eng,buf);
    expect(ec);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    return inst;
}

fn func(s: const wrt::Store&, inst: i64, name: const u8[:]) -> wrt::FuncHandle {
    let f,e = wrt::store_export_func(s,inst,name);
    expect(e);
    return f;
}

fn position(c: wrt::ExecutionCursor) {
    print("pc ",c.instance," ",c.function_body," ",c.source_pc," ",c.prepared_pc);
}

fn values(vs: const wrt::DiagnosticValue[:]) {
    for v in vs {
        if v.kind == wtype::ValKind.Ref {
            let category = match v.category {
                Null => "null", Func => "func", Extern => "extern", I31 => "i31",
                Struct => "struct", Array => "array", Exn => "exception", Cont => "continuation",
            };
            print(category," ",v.identity);
        } else { print(v.kind," ",v.lo," ",v.hi); }
    }
}

fn report(d: const wrt::DiagnosticSnapshot&) {
    position(d.cursor);
    print("snapshot ",d.frame_count," ",d.operand_count," ",d.prompt_count," ",d.active_root_groups," ",
          d.published_value_count," ",d.truncated," ",d.pending_boundary_charged);
    if d.has_fuel { print("fuel ",d.remaining_fuel); }
    for f in d.frames {
        position(f.cursor);
        print("frame ",f.base," ",f.local_count," ",f.label_count," ",f.module_fingerprint);
        values(d.locals[f.locals_start..f.locals_start+min(64,f.local_count)]);
        for i in min(64,f.label_count) {
            let l = d.labels[f.labels_start+i];
            print("label ",l.start," ",l.end," ",l.height," ",l.params," ",l.results," ",l.is_loop," ",l.catches);
        }
    }
    for p in d.prompt_depths { print("prompt ",p.frames," ",p.operands); }
    values(d.operands);
    for n in d.memory_lengths { print("memory ",n); }
    for b in d.memory_prefixes { print(b as u32); }
    values(d.globals);
    for n in d.table_prefix_lengths { print("table ",n); }
    values(d.table_prefixes);
}

fn invalid_requests(eng: wrt::Engine&, s: wrt::Store&, f: wrt::FuncHandle) {
    var foreign = wrt::Store {};
    wrt::store_init(foreign,eng);
    assert(wrt::request_materialization_roundtrip(eng,foreign,f,0).kind == wtype::ErrorKind.Host);
    assert(wrt::request_materialization_roundtrip(eng,s,f,99999).kind == wtype::ErrorKind.Host);
    assert(wrt::request_materialization_roundtrip_after_visits(eng,s,f,0,100001).kind == wtype::ErrorKind.ResourceLimit);
    let none: wtype::ValType[0] = [];
    let host,e = wrt::store_create_host_func(eng,s,1,1,none,none);
    expect(e);
    assert(wrt::request_materialization_roundtrip(eng,s,wrt::func_handle(s,host),0).kind == wtype::ErrorKind.Host);
    var d = wrt::DiagnosticSnapshot {};
    assert(!wrt::execution_snapshot(s,d) && wrt::materialization_roundtrips(s) == 0);
}

// p064 observes the caller's charged host call from inside the callback.
// Repeat with a request for the nested guest to check invocation isolation.
fn reentry(nested: bool, fuel: u64, cancel: bool) {
    var cfg = wtype::config_all_phase3();
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = fuel;
    cfg.limits.max_call_depth = 10;
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    expect(wrt::store_add_host_func(eng,s,"env","callback",1,1,[wtype::vt_i32()],[wtype::vt_i32()]));
    let inst = load(eng,s,args()[1]);
    let run = func(s,inst,"run");
    let child = func(s,inst,"child");
    for i in 65536 { wrt::mem_write_u8(s,0,i as u64,0x5a); }
    if nested { expect(wrt::request_materialization_roundtrip(eng,s,child,2)); }
    else { expect(wrt::request_materialization_roundtrip(eng,s,run,7)); }
    var calls: i64 = 0;
    var d = wrt::DiagnosticSnapshot {};
    let out = wrt::invoke_handle_with_outcome(eng,s,run,[wtype::val_i32(21)]) { k,id =>
        assert(k == 1 && id == 1);
        calls += 1;
        assert(s.stack[s.stack.len-1] == wtype::val_i32(22));
        assert(wrt::mem_read_u8(s,0,8) == 21);
        if !nested {
            assert(wrt::execution_snapshot(s,d) && d.cursor.source_pc == 7 && d.remaining_fuel == fuel-8);
            assert(d.locals.len == 2 && d.locals[0].lo == 21 && d.locals[1].lo == 22);
            assert(d.operands.len == 1 && d.operands[0].lo == 22 && d.active_root_groups == 0);
        }
        let _,e = wrt::store_collect(s);
        expect(e);
        let result = wrt::invoke_handle(eng,s,child,[wtype::val_i32(22)]);
        expect(result.err);
        assert(s.last_results[result.results_start] == wtype::val_i32(44));
        if nested {
            assert(wrt::execution_snapshot(s,d) && d.cursor.source_pc == 2 && d.remaining_fuel == 97);
            assert(d.frame_count == 1 && d.active_root_groups == 1 && d.frames[0].base == 0);
            assert(d.operand_count == 2 && d.operands[0].lo == 22 && d.operands[1].lo == 2);
        }
        assert(d.pending_boundary_charged && d.memory_prefixes[8] == 21);
        wrt::mem_write_u8(s,0,8,99);
        if cancel { wrt::store_cancel(s); }
        result
    };
    if cancel {
        assert(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "execution cancelled");
    } else if fuel < 11 {
        assert(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "fuel exhausted");
    } else {
        expect(out.err);
        assert(s.last_results[out.results_start] == wtype::val_i32(66));
    }
    assert(calls == (if fuel >= 8 { 1 } else { 0 }) && wrt::materialization_roundtrips(s) == (calls as u64));
    for i in 65536 {
        let expected = if fuel < 3 { 0x5a } else if i == 8 { if calls == 1 { 99 } else { 21 } }
                       else if i > 8 && i < 12 { 0 } else { 0x5a };
        assert(wrt::mem_read_u8(s,0,i as u64) == expected);
    }
}

fn check_i32(eng: wrt::Engine&, s: wrt::Store&, f: wrt::FuncHandle, x: i32, expected: i32) {
    let out = wrt::invoke_handle(eng,s,f,[wtype::val_i32(x)]);
    expect(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1);
    assert(s.last_results[out.results_start] == wtype::val_i32(expected));
}

// p134 reuses one compiled module across two Stores. Alternate invocations
// and check each memory again after the other Store has written its own.
fn two_stores(eng: wrt::Engine&) {
    var bytes: u8[>..] = [];
    assert(read_file(args()[3],bytes));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a,eng);
    wrt::store_init(b,eng);
    let ai,ea = wrt::instantiate_module(eng,a,m);
    let bi,eb = wrt::instantiate_module(eng,b,m);
    expect(ea);
    expect(eb);
    let fa = func(a,ai,"run");
    let fb = func(b,bi,"run");
    for _ in 20 {
        check_i32(eng,a,fa,21,66);
        check_i32(eng,b,fb,37,114);
        for j in 4 {
            assert(wrt::mem_read_u8(a,0,8+(j as u64)) == (if j == 0 { 21 } else { 0 }));
            assert(wrt::mem_read_u8(b,0,8+(j as u64)) == (if j == 0 { 37 } else { 0 }));
        }
    }
    var pool = wdec::Module {};
    var foreign = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(foreign,wtype::config_default()));
    var other = wrt::Store {};
    wrt::store_init(other,foreign);
    let _,bad = wrt::instantiate_module(foreign,other,m);
    assert(!wtype::err_is_ok(bad));
    assert(wrt::invoke_handle(foreign,other,fa,[wtype::val_i32(21)]).err.kind == wtype::ErrorKind.Host);
}

// p138 and p144 revisit the first body after calling all 66 exports.
fn sequence() {
    var cfg = wtype::config_all_phase3();
    cfg.limits.has_fuel = true;
    cfg.limits.fuel = 100;
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    two_stores(eng);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let integer = load(eng,s,args()[4]);
    let eqz = func(s,integer,"i32_eqz");
    for _ in 4 { check_i32(eng,s,eqz,0,1); }
    let inst = load(eng,s,args()[1]);
    let first = func(s,inst,"f00");
    for _ in 5 { check_i32(eng,s,first,2147483647,2147483647); }
    for _ in 4 { check_i32(eng,s,first,7,7); }
    for j in 66 {
        var name: u8[>..] = [];
        format(name,if j < 10 { "f0" } else { "f" },j);
        check_i32(eng,s,func(s,inst,name),7,7+(j as i32));
    }
    check_i32(eng,s,first,7,7);
    wrt::store_cancel(s);
    let out = wrt::invoke_handle(eng,s,first,[wtype::val_i32(7)]);
    assert(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "execution cancelled");
    wrt::store_reset_cancellation(s);
    check_i32(eng,s,first,7,7);
}

fn main() {
    if args()[2] == "sequence" { sequence(); return; }
    if args()[2] == "reentry" {
        for fuel in 12 { reentry(false,fuel as u64,false); }
        reentry(false,100,false);
        reentry(true,100,false);
        reentry(false,100,true);
        return;
    }
    let budget = number(7);
    if args()[2] == "generated" {
        for fuel in 0..budget { run_case(fuel,false); }
    }
    run_case(budget,true);
}

fn run_case(fuel: i64, observe: bool) {
    let mode = args()[2];
    var cfg = wtype::config_all_phase3();
    if starts_with(mode,"depth") || starts_with(mode,"stack") {
        let n,ok = parse_int(mode[5..]);
        assert(ok);
        if starts_with(mode,"depth") { cfg.limits.max_call_depth = n; }
        else { cfg.limits.max_stack_height = n; }
    }
    if mode == "generated" { cfg.features = wtype::features_mvp(); }
    if fuel >= 0 { cfg.limits.has_fuel = true; cfg.limits.fuel = fuel as u64; }
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let none: wtype::ValType[0] = [];
    var callee: i64 = -1;
    if mode == "tick" || mode == "collect" {
        expect(wrt::store_add_host_func(eng,s,"host",mode,1,1,none,none));
    } else if mode == "cross" {
        callee = load(eng,s,args()[8]);
        let step = func(s,callee,"step");
        wrt::store_define_link(s,"other","step",wrt::ExternVal {kind: wtype::ExternalKind.Func,addr: step.addr});
    }
    let inst = load(eng,s,args()[1]);
    let run = func(s,inst,args()[3]);
    let hook = func(s,if mode == "cross" && args()[4] == "step" { callee } else { inst },args()[4]);
    var inputs: wtype::Value[>..] = [];
    if mode == "mixed" {
        inputs.append([wtype::val_i32(-21),wtype::val_u64(0x8000000000000000),
                       wtype::val_f32_bits(0xff812345),wtype::val_f64_bits(0x8000000000000000)]);
    } else if mode == "wide" {
        inputs.append([wtype::val_i64(17),wtype::val_i64(-91)]);
    } else if mode == "i64" {
        for j in 8..args().len { inputs.push(wtype::val_i64(number(j))); }
    } else if args()[3] == "store_kinds" {
        inputs.append([wtype::val_i32(-2),wtype::val_i64(0x01020304800180ff),
                       wtype::val_f32_bits(0x80000000),wtype::val_f64_bits(0xfff8000000012345)]);
    } else if mode != "cross" {
        for j in 8..args().len { inputs.push(wtype::val_i32(number(j) as i32)); }
    }
    if mode == "resume" {
        let start = wrt::invoke_handle(eng,s,hook,inputs);
        assert(start.kind == wrt::OutcomeKind.Suspended);
        let _,e = wrt::store_collect(s);
        expect(e);
        inputs.push(wtype::val_ref(start.continuation));
    }
    if mode == "repeat" {
        var previous = wrt::DiagnosticSnapshot {};
        expect(wrt::request_materialization_roundtrip(eng,s,hook,0));
        expect(wrt::invoke_handle(eng,s,run,inputs).err);
        assert(wrt::execution_snapshot(s,previous) && previous.cursor.source_pc == 0);
        expect(wrt::request_materialization_roundtrip_after_visits(eng,s,hook,1,1));
        assert(!wrt::execution_snapshot(s,previous));
        expect(wrt::invoke_handle(eng,s,run,inputs).err);
        assert(!wrt::execution_snapshot(s,previous));
        expect(wrt::invoke_handle(eng,s,run,inputs).err);
        assert(wrt::execution_snapshot(s,previous) && previous.cursor.source_pc == 1);
    }
    if mode == "warm" { expect(wrt::invoke_handle(eng,s,run,inputs).err); }
    if mode == "invalid" { invalid_requests(eng,s,run); }
    if mode == "foreign" {
        var other = wrt::Store {};
        wrt::store_init(other,eng);
        let _ = load(eng,other,args()[1]);
        assert(wrt::invoke_handle(eng,other,run,inputs).err.kind == wtype::ErrorKind.Host);
    }
    if mode == "fill" {
        var seed: u8[>..] = [];
        seed.resize(65536,0x5a);
        expect(wrt::mem_write_slice(s,0,0,seed));
    }
    if mode == "cancel" { wrt::store_cancel(s); }
    if mode == "first" {
        expect(wrt::request_materialization_roundtrip(eng,s,hook,number(5)));
    } else if observe {
        expect(wrt::request_materialization_roundtrip_after_visits(eng,s,hook,number(5),number(6)));
    }
    if mode == "other" {
        let other = load(eng,s,args()[1]);
        let second = func(s,other,"run");
        let done = wrt::invoke_handle(eng,s,second,inputs);
        expect(done.err);
        assert(done.results_len == 1 && s.last_results[done.results_start] == wtype::val_i32(32));
        var view = wrt::DiagnosticSnapshot {};
        assert(!wrt::execution_snapshot(s,view));
    }
    var calls: i64 = 0;
    let out = wrt::invoke_handle_with_outcome(eng,s,run,inputs) { k,id =>
        assert(k == 1 && id == 1);
        calls += 1;
        if mode == "collect" {
            let gc,e = wrt::store_collect(s);
            expect(e);
            assert(gc.live == 1);
        }
        wrt::stack_result(wtype::err_ok())
    };
    if out.kind == wrt::OutcomeKind.Error {
        print("error ",out.err.kind," ",out.err.msg);
    } else {
        assert(out.kind == wrt::OutcomeKind.Returned);
        for j in out.results_len {
            let v = s.last_results[out.results_start+j];
            print("returned ",v.kind," ",v.lo," ",v.hi);
        }
    }
    if !observe { print("prefix ",fuel); }
    if mode == "prefix" || mode == "fill" || mode == "small" ||
        ((mode == "generated" || mode == "cancel") && s.mems.len > 0) {
        if mode != "generated" {
            let stats,e = wrt::store_collect(s);
            expect(e);
            print("gc ",stats.live," ",stats.reclaimed);
        }
        let h,lookup = wrt::store_export_handle(s,inst,"state");
        if wtype::err_is_ok(lookup) && h.kind == wtype::ExternalKind.Global {
            let state,eg = wrt::store_get_global(s,h);
            expect(eg);
            print("state ",wtype::val_as_i32(state));
        }
        let n: i64 = if mode == "small" { 256 } else { 65536 };
        assert(s.mems[0].byte_len == (n as u64));
        let initial: u8 = if mode == "fill" { 0x5a } else { 0 };
        for j in n {
            let b = wrt::mem_read_u8(s,0,j as u64);
            if b != initial { print("byte ",j," ",b as u32); }
        }
    }
    if !observe { return; }
    print("counts ",calls," ",wrt::materialization_roundtrips(s));
    var d = wrt::DiagnosticSnapshot {};
    if wrt::execution_snapshot(s,d) { report(d); }
}
