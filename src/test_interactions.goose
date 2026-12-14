// Store assertions adapted from wtime-conformance/tests/interactions.rs.
// scripts/check_interactions.py obtains the modules directly from those tests.
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.gc;
import runtime.host;
import runtime.memory_views;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("interaction failed: ",label); exit(1); }
}

fn require(err: wtype::Error) {
    if !wtype::err_is_ok(err) { print("interaction error: ",err.kind," ",err.msg); exit(1); }
}

fn load(eng: wrt::Engine&, file: const u8[:]) -> wrt::ModuleHandle {
    let argv = args();
    var path: u8[>..] = [];
    format(path,argv[1],"/",file,".wasm");
    var bytes: u8[>..] = [];
    check(read_file(path,bytes),file);
    let id,e = wrt::engine_compile_module(eng,bytes);
    require(e);
    return id;
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, id: wrt::ModuleHandle) -> i64 {
    let inst,e = wrt::instantiate_module(eng,s,id);
    require(e);
    return inst;
}

fn exported(s: const wrt::Store&, inst: i64, name: const u8[:]) -> u32 {
    let f,found = wrt::store_instance_export(s,inst,name);
    check(found && f.kind == wtype::ExternalKind.Func,name);
    return f.addr;
}

fn call(eng: wrt::Engine&, s: wrt::Store&, inst: i64, name: const u8[:]) -> wrt::RunOutcome {
    let f = exported(s,inst,name);
    return wrt::invoke_func(eng,s,f,[]);
}

fn result(s: const wrt::Store&, out: wrt::RunOutcome, expected: i32) {
    require(out.err);
    check(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1
        && s.last_results[out.results_start] == wtype::val_i32(expected),"guest result");
}

fn collector(eng: wrt::Engine&, constructor: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let m = load(eng,if constructor { "t115-0" } else { "t163_case_01-1" });
    var returns: wtype::ValType[>..] = [];
    if constructor { returns.push(wtype::vt_i32()); }
    require(wrt::store_add_host_func(eng,s,"env","collect",1,0,[],returns));
    let inst = instantiate(eng,s,m);
    let f = exported(s,inst,"run");
    var observed: i64 = 0;
    let out = wrt::invoke_func_with_host(eng,s,f,[]) { k,id =>
        check(k == 1 && id == 0,"collector identity");
        let stats,e = wrt::store_collect(s);
        require(e);
        if constructor {
            check(stats.live == 1,"constructor child live on the stack");
            s.stack.push(wtype::val_i32(9));
        } else {
            check(stats.live >= 3,"live descriptor, object and suspended segment");
        }
        observed += 1;
        wtype::err_ok()
    };
    result(s,out,77);
    check(observed == 1,"one collection");
    let stats,e = wrt::store_collect(s);
    require(e);
    if constructor {
        check(stats.reclaimed == 3,"reclaim child, descriptor and object");
        print("t115 constructor operand");
    } else {
        check(stats.live == 0,"consumed continuation releases object");
        let trap = call(eng,s,inst,"null-descriptor");
        check(trap.err.kind == wtype::ErrorKind.Trap,"null descriptor trap");
        print("t163_case_01 captured descriptor");
    }
}

fn compact(eng: wrt::Engine&) {
    let consumer = load(eng,"t163_case_02-1");
    for i in 4 {
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let child = i%2 == 1;
        let provider = load(eng,if child { "t163_case_02-2" } else { "t163_case_02-0" });
        if i < 2 {
            let inst = instantiate(eng,s,provider);
            wrt::store_register_instance(s,inst,"provider");
        } else {
            for j in 2 {
                let f,e = wrt::store_create_module_host_func(eng,s,provider,if child { 1 } else { 0 },0,if j == 0 { 20 } else { 22 });
                require(e);
                wrt::store_define_link(s,"provider",if j == 0 { "a" } else { "b" },wrt::ExternVal { addr: f, .. });
            }
        }
        let inst,link = wrt::instantiate_module(eng,s,consumer);
        if child {
            check(link.kind == wtype::ErrorKind.Link,"proper subtype rejected");
        } else {
            require(link);
            let f = exported(s,inst,"sum");
            let out = wrt::invoke_func_with_host(eng,s,f,[]) { k,id =>
                check(k == 0,"module host identity");
                s.stack.push(wtype::val_u32(id));
                wtype::err_ok()
            };
            result(s,out,42);
        }
    }
    print("t163_case_02 exact compact imports");
}

fn continuations(eng: wrt::Engine&, bind: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let m = load(eng,if bind { "t141-0" } else { "t142-0" });
    let inst = instantiate(eng,s,m);
    if bind {
        let run = call(eng,s,inst,"run");
        require(run.err);
        check(run.kind == wrt::OutcomeKind.Returned && run.results_len == 2
            && s.last_results[run.results_start] == wtype::val_i32(0)
            && s.last_results[run.results_start+1] == wtype::val_i32(1122),"lazy, ordered bind");
        let first = call(eng,s,inst,"calls");
        result(s,first,1);
        let misuse = call(eng,s,inst,"misuse");
        check(misuse.err.kind == wtype::ErrorKind.Trap,"consumed continuation");
        let last = call(eng,s,inst,"calls");
        result(s,last,1);
    } else {
        let nearest = call(eng,s,inst,"nearest");
        result(s,nearest,111);
        let unwind = call(eng,s,inst,"unwind");
        result(s,unwind,42);
    }
    let stats,e = wrt::store_collect(s);
    require(e);
    check(stats.live == 0 && s.cont_vals.len == 0 && s.cont_frames.len == 0 && s.cont_labels.len == 0,"empty continuation storage");
    print(if bind { "t141 ordered bind" } else { "t142 nearest prompt" });
}

fn suspension(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let provider = load(eng,"t146-0");
    let consumer = load(eng,"t146-1");
    let p = instantiate(eng,s,provider);
    wrt::store_register_instance(s,p,"provider");
    let inst = instantiate(eng,s,consumer);
    let outcome = call(eng,s,inst,"run");
    check(outcome.kind == wrt::OutcomeKind.Suspended,"first suspension");
    for i in 1..3 {
        let f,e = wrt::store_create_module_host_func(eng,s,consumer,i as u32,0,0);
        require(e);
        let forwarded = wrt::invoke_func_with_outcome(eng,s,f,[]) { k,id =>
            check(k == 0 && id == 0,"suspension callback");
            outcome
        };
        if i == 1 { check(forwarded.kind == wrt::OutcomeKind.Suspended,"compatible suspension"); }
        else { check(forwarded.err.kind == wtype::ErrorKind.Host,"exact suspension type mismatch"); }
    }
    let f = exported(s,inst,"resume");
    let resumed = wrt::invoke_func(eng,s,f,[wtype::val_ref(outcome.continuation)]);
    result(s,resumed,77);
    print("t146 nominal suspension");
}

fn disabled(compact_imports: bool) {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    if compact_imports { cfg.features.compact_imports = false; }
    else { cfg.features.custom_page_sizes = false; }
    require(wrt::engine_init(eng,cfg));
    let argv = args();
    var path: u8[>..] = [];
    format(path,argv[1],if compact_imports { "/t163_case_02-1.wasm" } else { "/t163_case_03-0.wasm" });
    var bytes: u8[>..] = [];
    check(read_file(path,bytes),"disabled input");
    let _,e = wrt::engine_compile_module(eng,bytes);
    check(e.kind == wtype::ErrorKind.DisabledFeature,"disabled feature");
}

fn wide(eng: wrt::Engine&, s: wrt::Store&, views: wrt::MemoryViews&) {
    let m = load(eng,"t163_case_03-0");
    let inst = instantiate(eng,s,m);
    let initial = call(eng,s,inst,"run");
    result(s,initial,15);
    let ex,found = wrt::store_instance_export(s,inst,"shared");
    check(found && ex.kind == wtype::ExternalKind.Memory,"shared export");
    let h = wrt::handle(s,ex.kind,ex.addr);
    let shared,e = wrt::share_memory(s,views,h);
    require(e);
    let worker,spawn = wrt::spawn_memory_worker(s,views,0,0,shared);
    require(spawn);
    check(wrt::join_memory_worker(views,worker) == 0,"join shared memory worker");
    require(wrt::sync_shared_memory(s,views,shared));
    let after = call(eng,s,inst,"read");
    result(s,after,100);
    let dispatch = call(eng,s,inst,"dispatch");
    result(s,dispatch,21);
    for i in 3 {
        let name = if i == 0 { "unaligned" } else if i == 1 { "bounds" } else { "table-bounds" };
        let trap = call(eng,s,inst,name);
        check(trap.err.kind == wtype::ErrorKind.Trap,name);
    }
    print("t163_case_03 shared memory64 worker");
}

// Exercise a flat memory, growth across a host page and the owner's budget.
fn growth(eng: wrt::Engine&, s: wrt::Store&, v: wrt::MemoryViews&) -> wrt::ShareableMemory {
    let h,e = wrt::store_create_memory(s,wtype::MemoryType { limits: wtype::Limits { 1,true,4 }, shared: true, .. });
    require(e);
    let private,ep = wrt::store_create_memory(s,wtype::MemoryType { limits: wtype::Limits { 1,true,2 }, .. });
    require(ep);
    let _,bad = wrt::share_memory(s,v,private);
    check(bad.kind == wtype::ErrorKind.Host,"cannot share private memory");
    require(wrt::store_write_memory(s,h,65532,[7,6,5,4]));
    let shared,es = wrt::share_memory(s,v,h);
    require(es);
    var pool = wdec::Module {};
    var foreign = wrt::Engine { pool: pool, .. };
    require(wrt::engine_init(foreign,eng.config));
    let refused = wrt::with_imported_memory(foreign,s,v,shared) { other,mem =>
        let _ = other.store_id;
        let _ = mem.addr;
        check(false,"foreign import");
    };
    check(refused.kind == wtype::ErrorKind.Host,"reject cross-engine import");
    let child = wrt::with_imported_memory(eng,s,v,shared) { other,mem =>
        let word,read = wrt::mem_load_u32(other,mem.addr,65532);
        require(read);
        check(word == 0x04050607,"flat memory migration");
        let _,exceeded = wrt::mem_grow(other,mem.addr,2);
        check(!exceeded,"retain owner's budget");
        let old,ok = wrt::mem_grow(other,mem.addr,1);
        check(ok && old == 1,"grow imported memory");
        require(wrt::store_write_memory(other,mem,65535,[1,2,3,4]));
    };
    require(child);
    check(s.total_mem_bytes == 196608 && s.mems[h.addr].cur_pages == 2,"owner growth and accounting");
    let word,read = wrt::mem_load_u32(s,h.addr,65535);
    require(read);
    check(word == 0x04030201,"owner sees cross-page store");
    return shared;
}

fn sharing_limits() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_store_memory_bytes = 196608;
    require(wrt::engine_init(eng,cfg));
    var views = wrt::MemoryViews {};
    var previous = wrt::ShareableMemory {};
    let e = wrt::with_view_store(eng,views) { s,v => previous = growth(eng,s,v); };
    require(e);
    let retained = wrt::with_retained_memory(eng,views,previous) { reopened,mem =>
        let value,read = wrt::mem_load_u32(reopened,mem.addr,65535);
        require(read);
        check(reopened.store_id != previous.owner.store && value == 0x04030201,"retain beyond Store");
    };
    require(retained);
    require(wrt::close_memory_views(views));
    let again = wrt::with_view_store(eng,views) { s,v =>
        let stale = wrt::sync_shared_memory(s,v,previous);
        check(stale.kind == wtype::ErrorKind.Host,"reject expired capability");
    };
    require(again);
    require(wrt::close_memory_views(views));
    print("shared memory growth, budget and lifetime");
}

fn wide_worker(job: i64, lane: i64) -> i64 {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var other = wrt::Store {};
    require(wrt::init_memory_worker(eng,other,wtype::config_all_phase3()));
    let mem,e = wrt::import_worker_memory(other,0);
    require(e);
    let prior,read = wrt::mem_load_u32(other,mem.addr,16);
    require(read);
    check(prior == 12,"shared memory migration");
    require(wrt::store_write_memory(other,mem,16,[100,0,0,0]));
    return 0;
}

fn main() {
    if wrt::dispatch_memory_worker(wide_worker) { return; }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    require(wrt::engine_init(eng,wtype::config_all_phase3()));
    collector(eng,false);
    compact(eng);
    disabled(true);
    continuations(eng,true);
    continuations(eng,false);
    collector(eng,true);
    suspension(eng);
    var views = wrt::MemoryViews {};
    let e = wrt::with_view_store(eng,views) { s,v => wide(eng,s,v) };
    require(e);
    require(wrt::close_memory_views(views));
    disabled(false);
    sharing_limits();
}
