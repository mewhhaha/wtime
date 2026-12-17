import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.invoke;
import runtime.exec;
import runtime.linker;
import runtime.backtrace;
import runtime.results;

let NONE: wtype::Value[0] = [];

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn compile(eng: wrt::Engine&, name: const u8[:]) -> wrt::ModuleHandle {
    var path: u8[>..] = [];
    format(path,args()[1],"/",name);
    var bytes: u8[>..] = [];
    assert(read_file(path,bytes));
    let m,e = wrt::engine_compile_module(eng,bytes);
    expect(e);
    return m;
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle, name: const u8[:]) -> wrt::FuncHandle {
    let inst,e = wrt::instantiate_module(eng,s,m);
    expect(e);
    let f,ef = wrt::store_export_func(s,inst,name);
    expect(ef);
    return f;
}

fn report(eng: const wrt::Engine&, s: const wrt::Store&, out: wrt::RunOutcome) {
    assert(out.kind == wrt::OutcomeKind.Error);
    var frames: wtype::BacktraceFrame[>..] = [];
    wrt::capture_backtrace(eng,s,frames);
    assert(s.callback_traps.len == 0);
    diagnostic(wtype::err_with_backtrace(out.err,frames));
}

fn diagnostic(err: wtype::Error) {
    var msg: u8[>..] = [];
    wtype::format_error(msg,err);
    let code = if err.kind == wtype::ErrorKind.Trap { err.trap_code } else { wtype::TrapCode.Other };
    print(code," ",err.frames.len,"\n",msg);
}

fn named(limited: bool) {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    var cfg = wtype::config_default();
    if limited { cfg.limits.has_fuel = true; cfg.limits.fuel = 1; }
    expect(wrt::engine_init(eng,cfg));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let m = compile(eng,"named");
    let entry = instantiate(eng,s,m,"entry");
    var result = wrt::OwnedOutcome {};
    let err = wrt::invoke_into(eng,s,entry,NONE,result);
    if !limited {
        let tail,e = wrt::store_export_func(s,0,"tail_entry");
        expect(e);
        let fail = wrt::invoke_handle(eng,s,tail,NONE);
        // Grow the module byte pool after a different invocation has trapped.
        for i in 64 { let _ = compile(eng,"named"); }
        diagnostic(err);
        report(eng,s,fail);
    } else { diagnostic(err); }
}

fn linked(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle, target: wrt::FuncHandle) -> wrt::FuncHandle {
    var links = wrt::Linker {};
    wrt::linker_init(links,eng);
    expect(wrt::linker_define(links,"env","cb",target));
    let inst,e = wrt::linker_instantiate(links,eng,s,m);
    expect(e);
    let outer,ef = wrt::store_export_func(s,inst,"outer");
    expect(ef);
    return outer;
}

fn main() {
    named(false);
    named(true);
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let callee = compile(eng,"callee");
    let leaf = instantiate(eng,s,callee,"leaf");
    let caller = compile(eng,"caller");
    let outer = linked(eng,s,caller,leaf);
    let direct = wrt::invoke_handle(eng,s,outer,NONE);
    report(eng,s,direct);
    let bad = compile(eng,"bad");
    let after = compile(eng,"after");
    let empty: wtype::ValType[0] = [];
    var saved = wrt::OwnedOutcome {};
    var nested = wrt::OwnedOutcome {};
    for mode in 5 {
        let h,e = wrt::store_create_host_func(eng,s,3,4,empty,[wtype::vt_i32()]);
        expect(e);
        let f = linked(eng,s,if mode == 1 { after } else { caller },wrt::func_handle(s,h));
        let err = wrt::invoke_into_with_host(eng,s,f,NONE,saved) { k,id =>
            assert(k == 3 && id == 4);
            let inner = if mode == 4 {
                wrt::stack_result(wrt::invoke_into(eng,s,leaf,NONE,nested))
            } else { wrt::invoke_handle(eng,s,leaf,NONE) };
            assert(inner.err.trap_code == wtype::TrapCode.IntegerDivisionByZero);
            var result = inner;
            if mode == 1 {
                s.stack.push(wtype::val_i32(42));
                result = wrt::stack_result(wtype::err_ok());
            } else if mode == 2 {
                let trap = instantiate(eng,s,bad,"trap");
                let extra = wrt::invoke_handle(eng,s,trap,NONE);
                assert(extra.err.trap_code == wtype::TrapCode.Unreachable);
            } else if mode == 3 {
                result = wrt::stack_result(wtype::err_trap(wtype::TrapCode.Unreachable,"new host trap"));
            }
            result
        };
        assert(s.callback_traps.len == 0);
        diagnostic(err);
    }
    let invalid = instantiate(eng,s,bad,"trap");
    let fallback = wrt::invoke_handle(eng,s,invalid,NONE);
    report(eng,s,fallback);
}
