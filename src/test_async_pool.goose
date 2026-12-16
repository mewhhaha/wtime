// Port of pooling_total_stacks_enforces_capacity_and_reuses_warm_stacks.
// Poll two Stores in turn. Only the guest segment moves to a joined task.
import std;
import os;
import types.error;
import types.features;
import runtime.store;
import runtime.memory_views;
import runtime.view_io;
import wasi.store_cont;
import decode.module;
import component.linker;
import component.native;
import component.resource;
import component.error;
import aot.serialized;
import wasi.store_machine;

fn good(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

fn bind(eng: wrt::Engine&, s: wrt::Store&, inst: wcomp::ComponentInstance&,
    raw: const u8[:], image: waot::ModuleImage) -> u32 {
    wrt::store_init(s,eng);
    assert(good(wrt::store_add_host_func(eng,s,"env","pause",wrt::HOST_COMPONENT,1,[],[wtype::vt_i32()])));
    let ok = wcomp::ComponentErrorKind.None;
    assert(wcomp::native_modules(eng,inst,raw,[image],[0]).kind == ok);
    let group = wcomp::new_bag(inst.bindings);
    fn reject(kind: u32, addr: u32) -> wtype::Error {
        return wtype::err_new(wtype::ErrorKind.Host,"unexpected initializer callback");
    }
    assert(wcomp::bind_native(eng,s,inst,0,group,reject).kind == ok);
    let index = wcomp::binding_index(inst.bindings,group,"run",wcomp::CORE_FUNC,false);
    assert(index >= 0);
    return s.funcs[inst.bindings.members[index].index].host_id;
}

fn call(s: wrt::Store&, inst: wcomp::ComponentInstance&, id: u32, poll: wwasi::NativePoll&) -> wtype::Error {
    fn pause(kind: u32, addr: u32) -> wtype::Error {
        assert(kind == wrt::HOST_COMPONENT && addr == 1);
        s.pause_after_host = true;
        return wtype::err_ok();
    }
    if !poll.waiting { return wcomp::start_native_export(s,inst,id,poll,pause); }
    s.stack.push(wtype::val_i32(99));
    return wcomp::drive_native_export(s,inst,id,0,-1,[],poll,wtype::err_ok(),pause);
}

fn contender(fd: i64, limit: i64) -> i64 {
    var pool = wwasi::NativePool {};
    pool.stacks.budget = wwasi::StackBudget { fd,limit };
    var poll = wwasi::NativePoll { enabled: true, .. };
    let err = wwasi::acquire_async_root(&pool,poll);
    if err.kind == wtype::ErrorKind.ResourceLimit { return 2; }
    if !good(err) || !poll.charged { return -1; }
    wwasi::release_async_roots(&pool,1);
    return if pool.stacks.failed { -1 } else { 1 };
}

fn compete(budget: wwasi::StackBudget) -> i64 {
    let worker = wrt::view_spawn(budget.fd,budget.limit,0,0);
    assert(worker > 0);
    return wrt::view_join(worker);
}

fn main() {
    if wrt::dispatch_memory_worker(contender) { return; }
    var raw: u8[>..] = [];
    var version: u8[>..] = [];
    var image = waot::ModuleImage {};
    waot::store_version(waot::StoreProfile {},version);
    assert(read_file(args()[1],raw) && waot::module_envelope(raw,version,image).len == 0);
    var module = wdec::Module {};
    var eng = wrt::Engine { pool: module, .. };
    assert(good(wrt::engine_init(eng,wtype::config_all_phase3())));
    var pool = wwasi::NativePool {};
    var budget = wwasi::open_stack_budget(1);
    assert(budget.fd >= 0);
    pool.stacks.budget = budget;
    var a = wrt::Store {};
    var b = wrt::Store {};
    var la = wcomp::ComponentLinker {};
    var lb = wcomp::ComponentLinker {};
    var ta = wcomp::ResourceTable {};
    var tb = wcomp::ResourceTable {};
    var first = wcomp::ComponentInstance { native_pool: &pool,bindings: la,resources: ta, .. };
    var second = wcomp::ComponentInstance { native_pool: &pool,bindings: lb,resources: tb, .. };
    let fa = bind(eng,a,first,raw,image);
    let fb = bind(eng,b,second,raw,image);
    var pa = wwasi::NativePoll { enabled: true, .. };
    var pb = wwasi::NativePoll { enabled: true, .. };
    assert(good(call(a,first,fa,pa)) && pa.waiting);
    let denied = call(b,second,fb,pb);
    assert(denied.kind == wtype::ErrorKind.ResourceLimit && !pb.waiting && second.native_depth == 0);
    assert(pool.stacks.active == 1 && compete(budget) == 2);
    a.native_signal_recovery = true;
    assert(good(call(a,first,fa,pa)) && !pa.waiting && a.stack.pop() == wtype::val_i32(99));
    assert(pool.stacks.active == 0 && compete(budget) == 1);
    b.native_signal_recovery = true;
    assert(good(call(b,second,fb,pb)) && pb.waiting);
    b.native_signal_recovery = false;
    assert(good(call(b,second,fb,pb)) && !pb.waiting && b.stack.pop() == wtype::val_i32(99));
    assert(pool.stacks.active == 0 && compete(budget) == 1);
    assert(good(call(a,first,fa,pa)) && pa.waiting);
    wcomp::release_native(first);
    assert(pool.stacks.active == 0 && compete(budget) == 1);
    wcomp::release_native(second);
    wwasi::drain_native_pool(pool);
    assert(!pool.stacks.failed && wwasi::close_stack_budget(budget));
    print("Async Store contention, resume across joined tasks and abandoned root release passed");
}
