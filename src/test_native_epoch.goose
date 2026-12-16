import std;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.budget;
import runtime.memory_views;
import runtime.view_io;
import component.linker;
import component.native;
import component.resource;
import component.error;
import aot.serialized;
import wasi.store_epoch;

fn tick(base: i64, lane: i64) -> i64 {
    let first = wwasi::increment_epoch(base);
    let began = clock_ns();
    while clock_ns()-began < 5000000 {}
    let second = wwasi::increment_epoch(base);
    return if first == 1 && second == 2 { 1 } else { 0 };
}

fn ok(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn main() {
    if wrt::dispatch_memory_worker(tick) { return; }
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    assert(ok(wrt::engine_init(eng,wtype::config_all_phase3())));
    var clock = wwasi::EpochClock {};
    assert(wwasi::open_epoch_clock(clock,eng));
    assert(wwasi::registered_epoch_store_count(clock) == 0);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    assert(wwasi::register_epoch_store(clock,s));
    assert(!wwasi::register_epoch_store(clock,s));
    let word = s.budget.interrupt_word;
    wrt::set_execution_limits(s,wrt::ExecutionLimits { has_fuel: true, fuel: 1000000, .. });
    assert(word != 0 && s.budget.interrupt_word == word);
    wrt::set_execution_limits(s,wrt::ExecutionLimits {});
    assert(wwasi::set_epoch_deadline(s,2));
    var peer = wrt::Store {};
    wrt::store_init(peer,eng);
    assert(wwasi::register_epoch_store(clock,peer));
    assert(wwasi::set_epoch_deadline(peer,3));
    assert(wwasi::registered_epoch_store_count(clock) == 2 && !wwasi::close_epoch_clock(clock));

    var data: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile { epoch: true, .. },version);
    assert(read_file(args()[1],data) && waot::module_envelope(data,version,image).len == 0);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    assert(wcomp::native_modules(eng,inst,data,[image],[0]).kind == wcomp::ComponentErrorKind.None);
    let group = wcomp::new_bag(inst.bindings);
    assert(ok(wrt::store_add_host_func(eng,s,"env","on_enter",wrt::HOST_COMPONENT,1,[],[])));
    var worker: i64 = 0;
    let owner = wrt::view_io(15,0,0,0);
    var callback_tid: i64 = 0;
    fn enter(kind: u32, addr: u32) -> wtype::Error {
        assert(kind == wrt::HOST_COMPONENT && addr == 1 && worker == 0);
        callback_tid = wrt::view_io(15,0,0,0);
        worker = wrt::view_spawn(clock.base,0,0,0);
        assert(worker > 0);
        return wtype::err_ok();
    }
    assert(wcomp::bind_native(eng,s,inst,0,group,enter).kind == wcomp::ComponentErrorKind.None);
    fn lookup(name: const u8[:]) -> u32 {
        let at = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
        assert(at >= 0);
        return s.funcs[inst.bindings.members[at].index].host_id;
    }
    let add = lookup("add1");
    s.stack.push(wtype::val_i32(41));
    assert(ok(wcomp::native_export(s,inst,add,enter)) && s.stack.pop().lo == 42);
    let spin = lookup("spin");
    fn moved() -> wtype::Error {
        let tid = wrt::view_io(15,0,0,0);
        assert(tid > 0 && tid != owner && s.budget.interrupt_word == word);
        let failure = wcomp::native_export(s,inst,spin,enter);
        assert(callback_tid == tid && wrt::view_join(worker) == 1);
        return failure;
    }
    assert(!ok(wcomp::with_native_owner(peer,inst,moved)));
    let e = wcomp::with_native_owner(s,inst,moved);
    assert(callback_tid != 0 && wrt::view_io(15,0,0,0) == owner);
    assert(e.trap_code == wtype::TrapCode.Interrupt && e.msg == "execution interrupted");
    assert(wwasi::epoch_load(peer.budget.interrupt_word as i64,0) == 0);
    for i in 2 {
        if i == 1 { assert(wwasi::set_epoch_deadline(s,0)); }
        s.stack.push(wtype::val_i32(1));
        assert(wcomp::native_export(s,inst,add,enter).trap_code == wtype::TrapCode.Interrupt);
        assert(s.stack.len == 0);
    }
    assert(wwasi::set_epoch_deadline(s,3));
    s.stack.push(wtype::val_i32(99));
    assert(ok(wcomp::native_export(s,inst,add,enter)) && s.stack.pop().lo == 100);
    wcomp::release_native(inst);
    assert(wwasi::unregister_epoch_store(clock,s) && !wwasi::unregister_epoch_store(clock,s));
    assert(wwasi::registered_epoch_store_count(clock) == 1);
    assert(wwasi::increment_epoch(clock.base) == 3);
    assert(wwasi::epoch_load(peer.budget.interrupt_word as i64,0) == 0x7fff0002);
    assert(wwasi::unregister_epoch_store(clock,peer));
    assert(wwasi::registered_epoch_store_count(clock) == 0 && wwasi::close_epoch_clock(clock));
    print("Native epoch ticker interrupted a live guest, held entry until rearmed and isolated peer deadlines");
}
