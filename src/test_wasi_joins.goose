import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.host;
import runtime.memory_views;
import runtime.view_io;
import wasi.thread_group;

fn require(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.msg); exit(1); }
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, memory: wrt::HostHandle) -> i64 {
    let argv = args();
    var bytes: u8[>..] = [];
    assert(read_file(argv[1],bytes));
    let m,em = wrt::engine_compile_module(eng,bytes);
    require(em);
    wrt::store_define_link(s,"env","memory",wrt::ExternVal { kind: wtype::ExternalKind.Memory,addr: memory.addr });
    let none: wtype::ValType[0] = [];
    let one: wtype::ValType[1] = [wtype::vt_i32()];
    require(wrt::store_add_host_func(eng,s,"env","child_join",1,1,none,none));
    require(wrt::store_add_host_func(eng,s,"wasi","thread-spawn",1,2,one,one));
    let inst,ei = wrt::instantiate_module(eng,s,m);
    require(ei);
    return inst;
}

fn invoke(eng: wrt::Engine&, s: wrt::Store&, inst: i64, ctx: wwasi::WasiThreadsCtx,
          name: const u8[:], arguments: const wtype::Value[:]) -> u64 {
    let f,found = wrt::store_instance_export(s,inst,name);
    assert(found);
    if ctx.child { wwasi::thread_ready(ctx); }
    let out = wrt::invoke_func_with_host(eng,s,f.addr,arguments) { kind,id =>
        assert(kind == 1);
        if id == 1 {
            assert(ctx.child);
            assert(wwasi::join_all_threads(ctx) == 0);
            let owner = wwasi::WasiThreadsCtx { ctx.address,false };
            assert(wwasi::join_all_threads(owner) == 0);
        } else {
            assert(id == 2);
            let arg = wtype::val_as_u32(s.stack.pop());
            s.stack.push(wtype::val_u32(wwasi::spawn_thread(ctx,arg)));
        }
        wtype::err_ok()
    };
    require(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned);
    return if out.results_len == 0 { 0 } else { s.last_results[out.results_start].lo };
}

fn retry_start() -> bool {
    let argv = args();
    return argv.len == 3 && argv[2] == "--retry";
}

fn child(ctx: wwasi::WasiThreadsCtx, tid: u32, arg: u32) -> i64 {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var s = wrt::Store {};
    require(wrt::init_memory_worker(eng,s,wtype::config_all_phase3()));
    // The Rust Store initializer rejects its first call before linking.
    if retry_start() && wrt::view_atomic(wrt::view_io(13,0,3,0),24,4,2,1,0) == 0 { return -1; }
    let memory,e = wrt::import_worker_memory(s,0);
    require(e);
    let inst = instantiate(eng,s,memory);
    let _ = invoke(eng,s,inst,ctx,"wasi_thread_start",[wtype::val_u32(tid),wtype::val_u32(arg)]);
    return 0;
}

fn read(base: i64, pos: u64) -> u64 {
    return wrt::view_atomic(base,pos,4,0,0,0);
}

fn observer(job: i64, address: i64) -> i64 {
    let _ = job;
    let ctx = wwasi::WasiThreadsCtx { address,false };
    let base = wrt::view_io(13,0,3,0);
    let _ = wrt::view_atomic(base,16,4,2,1,0);
    while read(base,16) < 2 { sleep_ms(1); }
    if wwasi::join_all_threads(ctx) != 0 || wwasi::active_threads(ctx) != 0 || read(base,8) != 2 { return -1; }
    let _ = wrt::view_atomic(base,20,4,2,1,0);
    return 0;
}

fn suite(eng: wrt::Engine&, s: wrt::Store&, v: wrt::MemoryViews&) {
    let memory,err = wrt::create_view_memory(s,v,wtype::MemoryType { limits: wtype::Limits { 1,true,2 },shared: true, .. });
    require(err);
    let shared,es = wrt::share_memory(s,v,memory);
    require(es);
    let base = s.mems[memory.addr].view_base;
    let inst = instantiate(eng,s,memory);
    if retry_start() {
        let retry = wwasi::with_wasi_threads(s,v,shared,1) { ctx =>
            assert(invoke(eng,s,inst,ctx,"spawn_one",[wtype::val_u32(111)]) == 0xffffffff);
            assert(wwasi::active_threads(ctx) == 0 && wwasi::spawned_count(ctx) == 0);
            let tid = invoke(eng,s,inst,ctx,"spawn_one",[wtype::val_u32(777)]);
            assert(tid > 0 && tid <= 0x1fffffff);
            assert(wwasi::join_all_threads(ctx) == 0 && wwasi::spawned_count(ctx) == 1);
            assert(read(base,0) == 777 && read(base,24) == 2);
        };
        require(retry);
        return;
    }
    let result = wwasi::with_wasi_threads(s,v,shared,4) { ctx =>
        assert(invoke(eng,s,inst,ctx,"spawn_pair",[]) == 1);
        while read(base,4) < 2 { sleep_ms(1); }
        let a,ea = wrt::spawn_memory_worker(s,v,1,ctx.address,shared);
        require(ea);
        let b,eb = wrt::spawn_memory_worker(s,v,2,ctx.address,shared);
        require(eb);
        while read(base,16) < 2 { sleep_ms(1); }
        sleep_ms(25);
        assert(read(base,20) == 0 && wwasi::active_threads(ctx) == 2);
        let _ = wrt::view_atomic(base,0,4,1,1,0);
        let _ = wrt::view_wait(base,0,0,0xffffffff,0);
        assert(wrt::join_memory_worker(v,a) == 0 && wrt::join_memory_worker(v,b) == 0);
        assert(read(base,8) == 2 && read(base,20) == 2);
    };
    require(result);
}

fn main() {
    if wwasi::dispatch_wasi_thread(child) || wrt::dispatch_memory_worker(observer) { return; }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    require(wrt::engine_init(eng,wtype::config_all_phase3()));
    var views = wrt::MemoryViews {};
    let e = wrt::with_view_store(eng,views) { s,v => suite(eng,s,v) };
    require(e);
    require(wrt::close_memory_views(views));
    if retry_start() { print("Failed initialization released the only worker slot for retry"); }
    else { print("Both child handles returned and both host joiners observed two completed children"); }
}
