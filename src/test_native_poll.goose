// Port the cancellation and stack lifetime checks in stack_switching.rs.
// The Python driver extracts the original metered module from the Rust test.
import std;
import os;
import wasi.store_machine;
import aot.serialized;
import component.resource;
import component.native;
import component.linker;
import component.error;
import types.error;
import types.features;
import decode.module;
import runtime.store;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("native poll: ",label); exit(1); }
}

fn ok(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn main() {
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    check(ok(wrt::engine_init(eng,wtype::config_all_phase3())),"engine");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    s.budget.has_fuel = true;
    s.budget.fuel = 1000000;
    var raw: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile { fuel: true, .. },version);
    let argv = args();
    check(read_file(argv[1],raw) && waot::module_envelope(raw,version,image).len == 0,"read native module");
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    inst.fiber_pool.limit = 4;
    inst.fiber_pool.bytes = 131072;
    let mapped = wcomp::native_modules(eng,inst,raw,[image],[0]);
    check(mapped.kind == wcomp::ComponentErrorKind.None,"native mapping");
    check(ok(wrt::store_add_host_func(eng,s,"env","wait_forever",wrt::HOST_COMPONENT,1,[],[wtype::vt_i32()])),"import");
    var callbacks: i64 = 0;
    fn wait(kind: u32, id: u32) -> wtype::Error {
        check(kind == wrt::HOST_COMPONENT && id == 1,"unexpected import");
        callbacks += 1;
        s.pause_after_host = true;
        return wtype::err_ok();
    }
    let group = wcomp::new_bag(inst.bindings);
    let bound = wcomp::bind_native(eng,s,inst,0,group,wait);
    check(bound.kind == wcomp::ComponentErrorKind.None,"bind");
    fn lookup(name: const u8[:]) -> u32 {
        let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
        check(at >= 0,"export");
        return s.funcs[inst.bindings.members[at].index].host_id;
    }
    let spin = lookup("run_spin");
    let nested = lookup("nested_wait");
    let previous = inst.native_active;
    var poll = wwasi::NativePoll { enabled: true,fuel_interval: 200, .. };
    for pass in 4 {
        s.budget.fuel = 1000000;
        let n: i32 = if pass == 0 { 2000 } else if pass == 2 { 100000 } else { 500 };
        let id = if pass == 1 { nested } else { spin };
        if id == spin { s.stack.push(wtype::val_i32(n)); }
        var err = wcomp::start_native_export(s,inst,id,poll,wait);
        check(ok(err) && poll.waiting,"first yield");
        if pass == 1 || pass == 2 {
            check(inst.native_depth == 1 && inst.fiber_pool.active == (if pass == 1 { 2 } else { 1 }),"parked stack count");
            check((poll.pending_debit == 0) == (pass == 1) && callbacks == 1,"reason for pause");
            wrt::store_cancel(s);
            let failure = if pass == 1 { wtype::err_new(wtype::ErrorKind.Host,"cancelled import") } else { wtype::err_ok() };
            err = wcomp::drive_native_export(s,inst,id,0,previous,[],poll,failure,wait);
            let expected = if pass == 1 { "cancelled import" } else { "execution interrupted" };
            check(!ok(err) && starts_with(err.msg,expected),"cancel");
            wrt::store_reset_cancellation(s);
        } else {
            var yields: i64 = 0;
            while poll.waiting {
                yields += 1;
                check(yields < 5000 && poll.pending_debit != 0,"unexpected pause");
                if yields <= 2 { check(ok(wcomp::collect_native_caller(inst,poll)),"trace parked continuation"); }
                err = wcomp::drive_native_export(s,inst,id,0,previous,[],poll,wtype::err_ok(),wait);
                check(ok(err),"resume");
            }
            check(yields >= (if pass == 0 { 5 } else { 1 }) && s.stack.pop() == wtype::val_i32(n),"spin result");
        }
        check(!poll.waiting && inst.native_depth == 0 && inst.fiber_pool.active == 0 && s.stack.len == 0,"release stacks");
    }
    check(callbacks == 1,"callback replay");
    wcomp::release_native(inst);
    print("Native continuation fuel yields, nested import cancellation, stack reclamation and Store reuse passed");
}
