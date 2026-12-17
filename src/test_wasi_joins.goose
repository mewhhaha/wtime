import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.budget;
import runtime.exec;
import runtime.invoke;
import runtime.host;
import runtime.memory_views;
import runtime.view_io;
import wasi.native;
import wasi.threads;
import wasi.command_threads;
import wasi.thread_group;
import wasi.thread_host;
import wasi.preview1_files;
import wasi.preview1;

fn require(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.msg); exit(1); }
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, memory: wrt::HostHandle, second: wrt::HostHandle = wrt::HostHandle {}) -> i64,wtype::Error {
    let argv = args();
    var bytes: u8[>..] = [];
    assert(read_file(argv[1],bytes));
    let m,em = wrt::engine_compile_module(eng,bytes);
    require(em);
    wrt::store_define_link(s,"env","memory",wrt::ExternVal { kind: wtype::ExternalKind.Memory,addr: memory.addr });
    if second.store != 0 {
        wrt::store_define_link(s,"env","mem0",wrt::ExternVal { kind: wtype::ExternalKind.Memory,addr: memory.addr });
        wrt::store_define_link(s,"env","mem1",wrt::ExternVal { kind: wtype::ExternalKind.Memory,addr: second.addr });
    }
    let none: wtype::ValType[0] = [];
    require(wrt::store_add_host_func(eng,s,"env","child_join",1,1,none,none));
    require(wwasi::register_wasi_threads(eng,s,m));
    require(wwasi::wasi_register_imports(eng,s));
    let inst,ei = wrt::instantiate_module(eng,s,m);
    if !wtype::err_is_ok(ei) { return -1,ei; }
    return inst,wwasi::wasi_attach_instance(s,inst);
}

fn call_guest(eng: wrt::Engine&, s: wrt::Store&, inst: i64, ctx: wwasi::WasiThreadsCtx,
          name: const u8[:], arguments: const wtype::Value[:]) -> wrt::RunOutcome {
    let f,found = wrt::store_instance_export(s,inst,name);
    assert(found);
    if ctx.child { wwasi::thread_ready(ctx); }
    var files = wwasi::Preview1Files {};
    let out = wrt::invoke_func_with_host(eng,s,f.addr,arguments) { kind,id =>
        if kind == 1 && id == 1 {
            assert(ctx.child);
            assert(wwasi::join_all_threads(ctx) == 0);
            let owner = wwasi::WasiThreadsCtx { ctx.address,false };
            assert(wwasi::join_all_threads(owner) == 0);
        }
        if kind != 1 { wwasi::dispatch_thread_host(ctx,files,s,kind,id) }
        else { wtype::err_ok() }
    };
    return out;
}

fn invoke(eng: wrt::Engine&, s: wrt::Store&, inst: i64, ctx: wwasi::WasiThreadsCtx,
          name: const u8[:], arguments: const wtype::Value[:]) -> u64 {
    let out = call_guest(eng,s,inst,ctx,name,arguments);
    require(out.err);
    assert(out.kind == wrt::OutcomeKind.Returned);
    return if out.results_len == 0 { 0 } else { s.last_results[out.results_start].lo };
}

fn retry_start() -> bool {
    let argv = args();
    return argv.len == 3 && argv[2] == "--retry";
}

fn child(ctx: wwasi::WasiThreadsCtx, tid: u32, arg: u32) -> wtype::Error {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var s = wrt::Store {};
    require(wwasi::init_thread_store(ctx,eng,s,wtype::config_all_phase3()));
    let argv = args();
    if argv.len == 3 && argv[2] == "--init-fuel" {
        wrt::set_execution_limits(s,wrt::ExecutionLimits { has_fuel: true,fuel: 100000, .. });
    }
    // The Rust Store initializer rejects its first call before linking.
    if retry_start() && wrt::view_atomic(wrt::view_io(13,0,3,0),24,4,2,1,0) == 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"simulated startup failure");
    }
    let memory,e = wrt::import_worker_memory(s,0);
    require(e);
    var second = wrt::HostHandle {};
    if argv.len == 3 && argv[2] == "--multi" {
        let h,other = wrt::import_worker_memory(s,1);
        if !wtype::err_is_ok(other) { return other; }
        second = h;
    }
    let inst,ei = instantiate(eng,s,memory,second);
    if !wtype::err_is_ok(ei) { return ei; }
    let out = call_guest(eng,s,inst,ctx,"wasi_thread_start",[wtype::val_u32(tid),wtype::val_u32(arg)]);
    return out.err;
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

// Match the original host library's bounded exhaustion and live-ID skip
// tests. Grow the command table while earlier workers are still live.
fn command_ids() {
    var header: u8[>..] = [];
    header.resize(wwasi::COMMAND_HEADER,0);
    let p = wwasi::native_store_frame(header);
    assert(p > 0);
    for id in 3 { assert(wwasi::reserve_command_id(p,4,3) == (id as u32)+1); }
    assert(wwasi::reserve_command_id(p,4,3) == 0);
    wwasi::release_command_id(p,2);
    assert(wwasi::reserve_command_id(p,4,3) == 2);
    assert(wwasi::reserve_command_id(p,4,3) == 0);
    let _ = wrt::view_atomic(p,8,8,1,0x1ffffffe,0);
    assert(wwasi::reserve_command_id(p,64) == 0x1fffffff);
    for i in 32 { assert(wwasi::reserve_command_id(p,64) == (i as u32)+4); }
    let _ = wrt::view_atomic(p,8,8,1,0x1ffffffe,0);
    assert(wwasi::reserve_command_id(p,64) == 36);
    wwasi::release_group(p,0);
}

fn cooperative_ids() {
    var g = wwasi::ThreadGroup {};
    var files = wwasi::Preview1Files {};
    var s = wrt::Store {};
    s.quantum = 1;
    g.workers.push(wwasi::Thread {});
    s.waiters.push(wrt::AtomicWaiter {});
    let expected: u32[3] = [1,0x1fffffff,2];
    for id in expected {
        if id == 0x1fffffff { g.next_tid = id; }
        s.stack.push(wtype::val_u32(0));
        require(wwasi::thread_dispatch(g,s,files,wrt::HOST_WASI,wwasi::WASI_THREAD_SPAWN));
        assert(wtype::val_as_u32(s.stack.pop()) == id);
    }
    assert(g.next_tid == 3);
}

fn suite(eng: wrt::Engine&, s: wrt::Store&, v: wrt::MemoryViews&) {
    let memory,err = wrt::create_view_memory(s,v,wtype::MemoryType { limits: wtype::Limits { 1,true,2 },shared: true, .. });
    require(err);
    let shared,es = wrt::share_memory(s,v,memory);
    require(es);
    let base = s.mems[memory.addr].view_base;
    let argv = args();
    if argv.len == 3 && argv[2] == "--wrap" {
        command_ids();
        cooperative_ids();
        let cfg = wwasi::WasiThreadsConfig { max_threads: 3, .. };
        let result = wwasi::with_wasi_threads(s,v,shared,cfg) { ctx =>
            let first = wwasi::spawn_thread(ctx,4);
            wwasi::group_write(ctx,24,0x1ffffffe);
            let last = wwasi::spawn_thread(ctx,8);
            let wrapped = wwasi::spawn_thread(ctx,12);
            print("TIDs ", first, " ",last," ",wrapped);
            let _ = wrt::view_atomic(base,0,4,1,1,0);
            let _ = wrt::view_wait(base,0,0,0xffffffff,0);
            assert(wwasi::join_all_threads(ctx) == 0);
            assert(first == 1 && last == 0x1fffffff && wrapped == 2);
            assert(read(base,4) == first && read(base,8) == last && read(base,12) == wrapped);
        };
        require(result);
        return;
    }
    if argv.len == 3 && (argv[2] == "--missing" || argv[2] == "--bad-type") {
        var bytes: u8[>..] = [];
        assert(read_file(argv[1],bytes));
        let m,e = wrt::engine_compile_module(eng,bytes);
        require(e);
        let failure = wwasi::register_wasi_threads(eng,s,m);
        assert(failure.kind == wtype::ErrorKind.Link);
        if argv[2] == "--missing" {
            assert(failure.msg == "wasi-threads module does not export function 'wasi_thread_start'");
        } else {
            assert(failure.msg == "export 'wasi_thread_start' must have signature (i32, i32) -> ()");
        }
        print("Registration rejected ",argv[2]);
        return;
    }
    if argv.len == 3 && argv[2] == "--multi" {
        let other,e = wrt::create_view_memory(s,v,wtype::MemoryType { limits: wtype::Limits { 1,true,2 },shared: true, .. });
        require(e);
        let another,es2 = wrt::share_memory(s,v,other);
        require(es2);
        let other_base = s.mems[other.addr].view_base;
        let parent,ei = instantiate(eng,s,memory,other);
        require(ei);
        var cfg = wwasi::WasiThreadsConfig { max_threads: 2, .. };
        let missing = wwasi::with_wasi_threads(s,v,shared,cfg) { ctx =>
            assert(invoke(eng,s,parent,ctx,"spawn_one",[]) == 0xffffffff);
            assert(read(base,0) == 0 && read(other_base,0) == 0);
        };
        require(missing);
        cfg.second = another;
        let result = wwasi::with_wasi_threads(s,v,shared,cfg) { ctx =>
            let tid = invoke(eng,s,parent,ctx,"spawn_one",[]);
            assert(tid > 0 && tid <= 0x1fffffff);
        };
        require(result);
        assert(read(base,0) == 0xaaaa && read(other_base,0) == 0xbbbb);
        print("Missing second import rejected and distinct bindings preserved");
        return;
    }
    let inst,ei = instantiate(eng,s,memory);
    require(ei);
    if argv.len == 3 && argv[2] == "--start-trap" {
        let rejected = wwasi::with_wasi_threads(s,v,shared,wwasi::WasiThreadsConfig { max_threads: 1, .. }) { ctx =>
            for _ in 2 {
                assert(invoke(eng,s,inst,ctx,"spawn_one",[]) == 0xffffffff);
                assert(wwasi::active_threads(ctx) == 0 && wwasi::spawned_count(ctx) == 0);
                assert(!wwasi::is_terminated(ctx));
            }
        };
        require(rejected);
        assert(read(base,0) == 3);
        print("Rejected two trapping start sections and released their slots");
        return;
    }
    if argv.len == 4 && argv[2] == "--files" {
        var files = wwasi::Preview1Files {};
        assert(wwasi::p1_mount(files,argv[3],"/work",false));
        let cfg = wwasi::WasiThreadsConfig { max_threads: 2, .. };
        let result = wwasi::with_thread_files(s,v,shared,cfg,files) { ctx =>
            let tid = invoke(eng,s,inst,ctx,"open_and_spawn",[]);
            assert(tid > 0 && tid <= 0x1fffffff);
            assert(wwasi::join_all_threads(ctx) == 0);
            let payload = "shared-fd-table-works!";
            assert(read(base,12) == payload.len as u64);
            for b,i in payload {
                assert(wrt::view_atomic(base,256+(i as u64),1,0,0,0) == b);
            }
            assert(invoke(eng,s,inst,ctx,"read_after_child_close",[]) == 8);
        };
        wwasi::p1_close_all(files);
        require(result);
        print("Child read and closed parent descriptor");
        return;
    }
    if retry_start() {
        let retry = wwasi::with_wasi_threads(s,v,shared,wwasi::WasiThreadsConfig { max_threads: 1, .. }) { ctx =>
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
    if argv.len == 3 && (argv[2] == "--rmw" || argv[2] == "--pair" || argv[2] == "--cap" ||
        argv[2] == "--writer" || argv[2] == "--nested") {
        let mode = argv[2];
        let cfg = wwasi::WasiThreadsConfig { max_threads: if mode == "--rmw" { 4 } else { 2 }, .. };
        let result = wwasi::with_wasi_threads(s,v,shared,cfg) { ctx =>
            if mode == "--rmw" {
                assert(invoke(eng,s,inst,ctx,"spawn_workers",[]) == 4);
                assert(wwasi::join_all_threads(ctx) == 0);
                assert(read(base,0) == 40000 && read(base,4) == 4);
                for i in 4 {
                    let tid = read(base,128+4*(i as u64));
                    assert(tid > 0 && tid == read(base,256+4*(i as u64)));
                    for j in i { assert(tid != read(base,128+4*(j as u64))); }
                }
            } else if mode == "--pair" {
                assert(invoke(eng,s,inst,ctx,"start_pair",[]) == 1);
                assert(wwasi::join_all_threads(ctx) == 0);
                assert(read(base,0) == 32 && read(base,12) == 16 && read(base,16) == 40912);
            } else if mode == "--cap" {
                for i in 2 {
                    let tid = invoke(eng,s,inst,ctx,"spawn_one",[wtype::val_u32(0)]);
                    assert(tid > 0 && tid <= 0x1fffffff);
                }
                let _ = invoke(eng,s,inst,ctx,"wait_ready_two",[]);
                assert(invoke(eng,s,inst,ctx,"spawn_one",[wtype::val_u32(0)]) == 0xffffffff);
                let _ = invoke(eng,s,inst,ctx,"release_all",[]);
                assert(wwasi::join_all_threads(ctx) == 0 && read(base,8) == 2);
                let _ = invoke(eng,s,inst,ctx,"spawn_one",[wtype::val_u32(1)]);
                assert(wwasi::join_all_threads(ctx) == 0 && read(base,8) == 3);
            } else {
                let name = if mode == "--writer" { "spawn_writer" } else { "spawn_root" };
                let tid = invoke(eng,s,inst,ctx,name,[]);
                assert(tid > 0 && tid <= 0x1fffffff);
            }
        };
        require(result);
        if mode == "--writer" { assert(read(base,0) == 1); }
        if mode == "--nested" { assert(read(base,0) == 1 && read(base,4) == 1); }
        print("Shared worker test passed ",mode);
        return;
    }
    if argv.len == 3 && (argv[2] == "--trap" || argv[2] == "--exit-0" || argv[2] == "--exit-42") {
        let trap = argv[2] == "--trap";
        let code: u32 = if argv[2] == "--exit-42" { 42 } else { 0 };
        let result = wwasi::with_wasi_threads(s,v,shared,wwasi::WasiThreadsConfig { max_threads: 4, .. }) { ctx =>
            let out = if trap { call_guest(eng,s,inst,ctx,"run_until_terminated",[]) }
                else { call_guest(eng,s,inst,ctx,"start_and_wait",[wtype::val_u32(code)]) };
            assert(out.kind == wrt::OutcomeKind.Error && out.err.kind == wtype::ErrorKind.ResourceLimit);
            let count = wwasi::join_all_threads(ctx);
            assert(wwasi::is_terminated(ctx) && wwasi::active_threads(ctx) == 0);
            let reason,found = wwasi::take_termination(ctx);
            assert(found && reason.exited == !trap);
            let _,again = wwasi::take_termination(ctx);
            assert(!again);
            if trap {
                assert(read(base,12) == 0x1111 && read(base,24) == reason.thread.tid);
                let error,ok = wwasi::recorded_error(ctx,0);
                assert(ok && count == 1 && error.tid == reason.thread.tid && error.message == "unreachable");
            } else {
                assert(read(base,8) == reason.thread.tid && reason.code == code);
                assert(count == (if code == 0 { 0 } else { 1 }));
            }
            wrt::store_reset_cancellation(s);
            let name = if trap { "try_spawn_again" } else { "try_spawn" };
            assert(invoke(eng,s,inst,ctx,name,[]) == 0xffffffff);
        };
        assert(wtype::err_is_ok(result) == (!trap && code == 0));
        assert(s.wasi_exited == !trap && (trap || s.wasi_exit_code == code as i32));
        print("Thread group terminated cleanly ",argv[2]);
        return;
    }
    if argv.len == 3 {
        let tiny = argv[2] == "--tiny-fuel";
        let init = argv[2] == "--init-fuel";
        let cfg = wwasi::WasiThreadsConfig { max_threads: 2,has_child_fuel: !init,child_fuel: if tiny { 10 } else { 100000 } };
        wrt::set_execution_limits(s,wrt::ExecutionLimits { has_fuel: true,fuel: 100000, .. });
        let result = wwasi::with_wasi_threads(s,v,shared,cfg) { ctx =>
            let n: u32 = if tiny { 5000 } else if init { 75 } else { 50 };
            let tid = invoke(eng,s,inst,ctx,"spawn_work",[wtype::val_u32(n)]);
            assert(tid > 0 && tid <= 0x1fffffff);
            let errors = wwasi::join_all_threads(ctx);
            if tiny {
                assert(errors == 1);
                let error,ok = wwasi::recorded_error(ctx,0);
                assert(ok && error.tid == tid && error.message == "out of fuel");
                assert(wwasi::spawn_thread(ctx,1) == 0xffffffff);
            } else {
                assert(errors == 0 && read(base,0) == n);
            }
        };
        print("Independent child Store fuel ",argv[2]);
        if tiny { assert(result.kind == wtype::ErrorKind.Host && result.msg == "out of fuel"); }
        else { require(result); }
        return;
    }
    let result = wwasi::with_wasi_threads(s,v,shared,wwasi::WasiThreadsConfig { max_threads: 4, .. }) { ctx =>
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
    else if args().len != 2 { return; }
    else { print("Both child handles returned and both host joiners observed two completed children"); }
}
