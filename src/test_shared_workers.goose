import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.cursor;
import runtime.host;
import runtime.memory_views;
import runtime.view_io;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("shared memory: ",label); exit(1); }
}

fn require(err: wtype::Error) {
    if !wtype::err_is_ok(err) { print("shared memory: ",err.kind," ",err.msg); exit(1); }
}

fn load(eng: wrt::Engine&, index: i64 = 1) -> wrt::ModuleHandle {
    let argv = args();
    var bytes: u8[>..] = [];
    check(read_file(argv[index],bytes),"read module");
    let id,e = wrt::engine_compile_module(eng,bytes);
    require(e);
    return id;
}

fn invoke(eng: wrt::Engine&, s: wrt::Store&, inst: i64, name: const u8[:], arguments: const wtype::Value[:]) -> u64 {
    let f,found = wrt::store_instance_export(s,inst,name);
    check(found && f.kind == wtype::ExternalKind.Func,name);
    let out = wrt::invoke_func(eng,s,f.addr,arguments);
    require(out.err);
    check(out.kind == wrt::OutcomeKind.Returned,name);
    return if out.results_len == 0 { 0 } else { s.last_results[out.results_start].lo };
}

const COUNT: i64 = 0;
const WAIT: i64 = 1;
const WIDE: i64 = 2;
const CANCEL: i64 = 3;
const RACE: i64 = 4;
const ORDER: i64 = 5;
const PUBLISH: i64 = 6;
const LANES: i64 = 7;
const GROW: i64 = 8;
const PROBE: i64 = 9;
const FOREIGN: i64 = 10;
const DIRECT: i64 = 11;
const LOOP: i64 = 12;

fn link(eng: wrt::Engine&, s: wrt::Store&, h: wrt::HostHandle) -> i64 {
    let m = load(eng);
    wrt::store_define_link(s,"env","mem",wrt::ExternVal { kind: wtype::ExternalKind.Memory, addr: h.addr });
    let inst,ei = wrt::instantiate_module(eng,s,m);
    require(ei);
    return inst;
}

fn read(base: i64, pos: u64 = 0, width: u64 = 8) -> u64 {
    return wrt::view_atomic(base,pos,width,0,0,0);
}

fn write(base: i64, value: u64, pos: u64 = 0, width: u64 = 8) {
    let _ = wrt::view_atomic(base,pos,width,1,value,0);
}

fn barrier(base: i64, count: u64) {
    let _ = wrt::view_atomic(base,128,8,2,1,0);
    let deadline = clock_ns()+5000000000;
    while read(base,128) < count { check(clock_ns() < deadline,"barrier timeout"); }
}

fn lane_stress(s: wrt::Store&, h: wrt::HostHandle, base: i64, lane: u64) {
    barrier(base,8);
    for i in 500 {
        let _ = wrt::view_atomic(base,lane,1,2,1,0);
        if lane%2 == 0 {
            loop {
                let cur = read(base,8+lane,2);
                if wrt::view_atomic(base,8+lane,2,8,cur,cur+1) == cur { break; }
            }
        } else {
            wrt::mem_write_u8(s,h.addr,16+lane,(((i as u64)+lane)&255) as u8);
        }
        if lane < 4 { let _ = wrt::view_atomic(base,24,4,2,1,0); }
        else { let _ = wrt::view_atomic(base,28,4,3,1,0); }
    }
}

fn wtime_thread(job: i64, lane: i64) -> i64 {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var s = wrt::Store {};
    require(wrt::init_memory_worker(eng,s,wtype::config_all_phase3()));
    let h,e = wrt::import_worker_memory(s,0);
    require(e);
    let base = s.mems[h.addr].view_base;
    if job == LOOP {
        // Poll br, br_if and br_table backedges in registers. A conversion
        // before the T045 loop forces local loop lowering. Moving it inside
        // the loop keeps cancellation coverage in the general interpreter.
        var bytes: u8[>..] = [];
        bytes.append([0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,7,5,1,1,'f',0,0,10]);
        if lane == 0 { bytes.append([9,1,7,0,3,64,12,0,11,11]); }
        else if lane == 1 { bytes.append([11,1,9,0,3,64,65,1,13,0,11,11]); }
        else if lane == 2 { bytes.append([12,1,10,0,3,64,65,0,14,0,0,11,11]); }
        else if lane == 3 { bytes.append([13,1,11,0,65,0,178,26,3,64,12,0,11,11]); }
        else { bytes.append([13,1,11,0,3,64,65,0,178,26,12,0,11,11]); }
        let m,ec = wrt::engine_compile_module(eng,bytes);
        require(ec);
        let i,ei = wrt::instantiate_module(eng,s,m);
        require(ei);
        let f,found = wrt::store_instance_export(s,i,"f");
        check(found,"loop export");
        let empty: wtype::Value[0] = [];
        // Signal the parent from inside the loop, then return to the
        // default worker policy without any further host interrupts.
        s.quantum = 64;
        s.poll_interrupt = true;
        let out = wrt::invoke_func_with_host(eng,s,f.addr,empty) { kind,id =>
            let _ = id;
            check(kind == wrt::HOST_INTERRUPT && s.poll_interrupt,"worker poll");
            check((eng.fast_code.len > 0) == (lane < 4),"worker execution path");
            s.quantum = 0;
            s.poll_interrupt = false;
            barrier(base,2);
            wtype::err_ok()
        };
        check(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "execution cancelled","cancel loop");
        check(s.frames.len == 0 && s.labels.len == 0 && s.stack.len == 0 && s.locals.len == 0
            && s.active_roots.len == 0 && s.active_root_groups == 0,"cancelled stacks");
        let types: wtype::ValType[0] = [];
        let host,eh = wrt::store_create_host_func(eng,s,0,0,types,types);
        require(eh);
        let blocked = wrt::invoke_func(eng,s,host,empty);
        check(blocked.err.kind == wtype::ErrorKind.ResourceLimit,"cancellation persists");
        wrt::store_reset_cancellation(s);
        let after = wrt::invoke_func_with_host(eng,s,host,empty) { k,id =>
            let _ = k; let _ = id;
            wtype::err_ok()
        };
        check(after.kind == wrt::OutcomeKind.Returned && after.results_len == 0,"host call after reset");
        return 0;
    }
    if job == DIRECT {
        // Each native worker has a separate Engine. Only the rendezvous
        // page is shared. The p064 guest defines its own private memory.
        let m = load(eng,2);
        let inst,ei = wrt::instantiate_module(eng,s,m);
        require(ei);
        let mem,em = wrt::store_export_handle(s,inst,"memory");
        require(em);
        barrier(base,2);
        for _ in 20 {
            let value = invoke(eng,s,inst,"run",[wtype::val_i32(lane as i32)]);
            check(value == 3*((lane as u64)+1),"worker call");
            var bytes: u8[>..] = [];
            require(wrt::store_read_memory(s,mem,8,4,bytes));
            check(bytes[0] == (lane as u8) && bytes[1] == 0 && bytes[2] == 0 && bytes[3] == 0,"worker isolation");
        }
        return 0;
    }
    if job == FOREIGN {
        check(wrt::view_io(18,0,0,0) == lane && wrt::view_io(15,0,0,0) != lane,"native thread in same process");
        let owner = wrt::HostHandle { wrt::view_io(17,base,1,0) as! u64,wtype::ExternalKind.Memory,wrt::view_io(17,base,4,0) as u32,1 };
        require(wrt::store_write_memory(s,h,7,[42]));
        var buf: u8[>..] = [];
        let err = wrt::store_read_memory(s,owner,0,1,buf);
        check(!wtype::err_is_ok(err),"foreign handle");
        return 0;
    }
    if job == LANES { lane_stress(s,h,base,lane as u64); return 0; }
    if job == ORDER || job == PUBLISH {
        let other,eo = wrt::import_worker_memory(s,1);
        require(eo);
        let b = s.mems[other.addr].view_base;
        if job == PUBLISH {
            let inst = link(eng,s,h);
            write(base,42);
            let _ = invoke(eng,s,inst,"fence",[]);
            write(b,1);
            return 0;
        }
        barrier(base,3);
        if lane == 0 { write(base,1); return read(b) as i64; }
        write(b,1);
        return read(base) as i64;
    }
    let inst = link(eng,s,h);
    if job == COUNT {
        barrier(base,5);
        let _ = invoke(eng,s,inst,"add",[]);
        return 0;
    }
    if job == GROW {
        barrier(base,5);
        for i in 1..8 {
            check(invoke(eng,s,inst,"grow",[wtype::val_i32(1)]) == (i as u64),"grow");
            require(wrt::store_write_memory(s,h,(i as u64)*65536-3,[17,34,51,68,85,102]));
        }
        return 0;
    }
    if job == PROBE {
        barrier(base,5);
        for _ in 1000 {
            let _ = wrt::view_atomic(base,0,8,2,1,0);
            let len = wrt::mem_byte_length(s,h.addr);
            check(len >= 65536 && len <= 524288 && wrt::mem_check_range(s,h.addr,len-8,8),"tail bounds");
            let _ = read(base,len-8);
            write(base,len,64+8*(lane as u64));
        }
        return 0;
    }
    if job == CANCEL {
        let f,found = wrt::store_instance_export(s,inst,"wait");
        check(found,"wait");
        let out = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(0),wtype::val_i64(-1)]);
        check(out.err.kind == wtype::ErrorKind.ResourceLimit && out.err.msg == "execution cancelled during atomic wait","cancel infinite wait");
        return 0;
    }
    if job == RACE { barrier(base,2); }
    var result: u64 = 0;
    if job == WIDE { result = invoke(eng,s,inst,"wide",[wtype::val_i64(-9)]); }
    else {
        let timeout: i64 = if job == RACE { 5000000000 } else { -9 };
        result = invoke(eng,s,inst,"wait",[wtype::val_i32(0),wtype::val_i64(timeout)]);
    }
    write(base,1,144+(lane as u64),1);
    let _ = wrt::view_atomic(base,136,8,2,1,0);
    return result as i64;
}

fn memory(s: wrt::Store&, views: wrt::MemoryViews&) -> wrt::ShareableMemory {
    let h,e = wrt::create_view_memory(s,views,wtype::MemoryType { limits: wtype::Limits { 1,true,8 }, shared: true, .. });
    require(e);
    let shared,es = wrt::share_memory(s,views,h);
    require(es);
    return shared;
}

fn spawn(s: wrt::Store&, v: wrt::MemoryViews&, job: i64, lane: i64, a: wrt::ShareableMemory,
         b: wrt::ShareableMemory = wrt::ShareableMemory {}) -> wrt::MemoryWorker {
    let token,e = wrt::spawn_memory_worker(s,v,job,lane,a,b);
    require(e);
    return token;
}

fn registered(base: i64, count: i64) {
    let deadline = clock_ns()+2000000000;
    while wrt::view_wait(base,0,1,0,0) != count { check(clock_ns() < deadline,"registrations"); }
}

fn suite(eng: wrt::Engine&, s: wrt::Store&, v: wrt::MemoryViews&) {
    let a = memory(s,v);
    let b = memory(s,v);
    let base = s.mems[a.owner.addr].view_base;
    let other = s.mems[b.owner.addr].view_base;
    let inst = link(eng,s,a.owner);
    let foreign = spawn(s,v,FOREIGN,wrt::view_io(18,0,0,0),a);
    check(wrt::join_memory_worker(v,foreign) == 0 && wrt::mem_read_u8(s,a.owner.addr,7) == 42,"shared import");
    check(wrt::join_memory_worker(v,foreign) == -1 && !wrt::cancel_memory_worker(v,foreign),"expired worker");
    write(base,0);
    for mode in 5 {
        write(base,0,128);
        let worker = spawn(s,v,LOOP,mode,a);
        barrier(base,2);
        check(wrt::cancel_memory_worker(v,worker) && wrt::join_memory_worker(v,worker) == 0,"cancelled loop");
    }
    write(base,0,128);
    print("t045 cancellation, frame cleanup and Store reuse");
    let first = spawn(s,v,DIRECT,21,a);
    let second = spawn(s,v,DIRECT,37,a);
    check(wrt::join_memory_worker(v,first) == 0 && wrt::join_memory_worker(v,second) == 0,"concurrent stores");
    check(read(base,128) == 2,"two workers entered");
    write(base,0,128);
    print("p134 two native workers, 40 direct calls with isolated memories");
    var workers: wrt::MemoryWorker[8] = [wrt::MemoryWorker {};8];
    for i in 4 { workers[i] = spawn(s,v,COUNT,i,a); }
    barrier(base,5);
    for i in 4 { check(wrt::join_memory_worker(v,workers[i]) == 0,"counter worker"); }
    check(read(base) == 4000 && read(other) == 0,"distinct counters");
    print("t134 and t130 foreign handles, 4000 increments and separate memories");
    write(base,0xfffffffe);
    check(wrt::view_atomic(base,0,4,2,3,0) == 0xfffffffe && read(base) == 1,"wrap");
    check(wrt::view_atomic(base,0,1,8,0x101,0x55) == 1 && read(base) == 0x55,"truncate");
    let f,found = wrt::store_instance_export(s,inst,"read");
    check(found,"read");
    for i in 2 {
        let pos: i32 = if i == 0 { 1 } else { 65536 };
        let out = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(pos)]);
        let expected = if i == 0 { wtype::TrapCode.UnalignedAtomic } else { wtype::TrapCode.MemoryOutOfBounds };
        check(out.err.kind == wtype::ErrorKind.Trap && out.err.trap_code == expected,"atomic access trap");
    }
    print("t131 subword wrap, compare exchange and traps");
    write(base,0);
    check(invoke(eng,s,inst,"wait",[wtype::val_i32(1),wtype::val_i64(-2)]) == 1,"mismatch");
    for i in 2 { check(invoke(eng,s,inst,"wait",[wtype::val_i32(0),wtype::val_i64(i)]) == 2,"timeout"); }
    let cancel = spawn(s,v,CANCEL,0,a);
    registered(base,1);
    check(wrt::cancel_memory_worker(v,cancel) && wrt::join_memory_worker(v,cancel) == 0,"cancel");
    registered(base,0);
    check(invoke(eng,s,inst,"notify",[wtype::val_i32(0),wtype::val_i32(-1)]) == 0,"removed");
    check(invoke(eng,s,inst,"wait",[wtype::val_i32(0),wtype::val_i64(0)]) == 2,"wait after cancel");
    for _ in 20 {
        write(base,0,136);
        let left = spawn(s,v,WAIT,0,a);
        let right = spawn(s,v,WIDE,1,a);
        registered(base,2);
        check(wrt::view_wait(other,0,0,2,0) == 0,"wrong memory");
        check(invoke(eng,s,inst,"notify",[wtype::val_i32(4),wtype::val_i32(2)]) == 0,"wrong address");
        for i in 2 {
            check(invoke(eng,s,inst,"notify",[wtype::val_i32(0),wtype::val_i32(1)]) == 1,"wake one");
            let deadline = clock_ns()+2000000000;
            while read(base,136) < ((i+1) as u64) { check(clock_ns() < deadline,"wake timeout"); }
            check(read(base,136) == ((i+1) as u64),"wake count");
            registered(base,1-i);
        }
        check(wrt::join_memory_worker(v,left) == 0 && wrt::join_memory_worker(v,right) == 0,"counted notification");
    }
    print("t133 mismatch, timeout, cancellation and 20 counted notifications");
    // Reusing an earlier registration slot must not let a newcomer
    // overtake a waiter that was already queued on this address.
    write(base,0,144);
    let first = spawn(s,v,WAIT,0,a);
    registered(base,1);
    let second = spawn(s,v,WIDE,1,a);
    registered(base,2);
    check(wrt::view_wait(base,0,0,1,0) == 1 && wrt::join_memory_worker(v,first) == 0,"first waiter");
    let last = spawn(s,v,WAIT,2,a);
    registered(base,2);
    check(wrt::view_wait(base,0,0,1,0) == 1,"wake oldest remaining");
    let until = clock_ns()+2000000000;
    while read(base,145,1) == 0 && read(base,146,1) == 0 { check(clock_ns() < until,"wait order deadline"); }
    check(read(base,145,1) == 1 && read(base,146,1) == 0,"older waiter skipped");
    check(wrt::view_wait(base,0,0,1,0) == 1,"last waiter");
    check(wrt::join_memory_worker(v,second) == 0 && wrt::join_memory_worker(v,last) == 0,"join by registration order");
    print("ordered notification after waiter replacement");
    for round in 200 {
        write(base,0);
        write(base,0,128);
        let waiter = spawn(s,v,RACE,0,a);
        barrier(base,2);
        if round%2 == 0 { sleep_ms(1); }
        write(base,1,0,4);
        let wakes = invoke(eng,s,inst,"notify",[wtype::val_i32(0),wtype::val_i32(1)]);
        let result = wrt::join_memory_worker(v,waiter);
        check((wakes == 1 && result == 0) || (wakes == 0 && result == 1),"lost wakeup");
    }
    print("200 store and notify races");
    for _ in 100 {
        write(base,0);
        write(other,0);
        write(base,0,128);
        let left = spawn(s,v,ORDER,0,a,b);
        let right = spawn(s,v,ORDER,1,a,b);
        barrier(base,3);
        let x = wrt::join_memory_worker(v,left);
        let y = wrt::join_memory_worker(v,right);
        check(x >= 0 && x <= 1 && y >= 0 && y <= 1 && x+y != 0,"store buffering");
    }
    write(base,0);
    write(other,0);
    let writer = spawn(s,v,PUBLISH,0,a,b);
    let deadline = clock_ns()+2000000000;
    while read(other) == 0 { check(clock_ns() < deadline,"publish"); }
    let _ = invoke(eng,s,inst,"fence",[]);
    check(read(base) == 42 && wrt::join_memory_worker(v,writer) == 0,"fence");
    print("t130 two-memory ordering in 100 races and fence visibility");
    for i in 4 { write(base,0,(i as u64)*8); }
    write(base,0,128);
    for i in 8 { workers[i] = spawn(s,v,LANES,i,a); }
    for i in 8 { check(wrt::join_memory_worker(v,workers[i]) == 0,"lane worker"); }
    for i in 8 {
        let lane = i as u64;
        check(read(base,lane,1) == 244,"byte lane");
        if i%2 == 0 { check(read(base,8+lane,2) == 500,"halfword lane"); }
        else { check(wrt::mem_read_u8(s,a.owner.addr,16+lane) == ((499+lane)&255),"ordinary write"); }
    }
    check(read(base,24,4) == 2000 && read(base,28,4) == 0xfffff830,"word lanes");
    print("8 mixed-width workers, 500 iterations each");
    write(base,0);
    write(base,0,128);
    for i in 4 { workers[i] = spawn(s,v,PROBE,i,a); }
    workers[4] = spawn(s,v,GROW,0,a);
    for i in 5 { check(wrt::join_memory_worker(v,workers[i]) == 0,"growth worker"); }
    // Observe the worker's growth before synchronizing local budget charges.
    let size,lookup = wrt::store_export_func(s,inst,"size");
    require(lookup);
    require(wrt::request_materialization_roundtrip(eng,s,size,0));
    check(invoke(eng,s,inst,"size",[]) == 8 && read(base) == 4000,"published size");
    var snapshot = wrt::DiagnosticSnapshot {};
    check(wrt::execution_snapshot(s,snapshot) && snapshot.memory_lengths[a.owner.addr] == 8*65536,
          "snapshot after worker growth");
    check(invoke(eng,s,inst,"grow",[wtype::val_i32(1)]) == 0xffffffff,"growth limit");
    for i in 1..8 {
        var buf: u8[>..] = [];
        require(wrt::store_read_memory(s,a.owner,(i as u64)*65536-3,6,buf));
        for j in 6 { check(buf[j] == (j+1)*17,"cross-page data"); }
    }
    require(wrt::sync_shared_memory(s,v,a));
    check(s.total_mem_bytes == 9*65536,"growth accounting");
    print("7 page boundaries, 4000 concurrent probes and growth limit");
}

fn aggregate(s: wrt::Store&, v: wrt::MemoryViews&) {
    let ty = wtype::MemoryType { limits: wtype::Limits { 1,true,1 }, shared: true, .. };
    let h,e = wrt::store_create_memory(s,ty);
    require(e);
    let shared,es = wrt::share_memory(s,v,h);
    require(es);
    let alias,ea = wrt::import_shared_memory(s,v,shared);
    require(ea);
    check(alias.addr != h.addr && s.total_mem_bytes == 65536,"charge shared backing once");
    let _,other = wrt::store_create_memory(s,ty);
    require(other);
    let _,err = wrt::store_create_memory(s,ty);
    check(err.kind == wtype::ErrorKind.ResourceLimit && s.total_mem_bytes == 131072,"aggregate memory limit");
    print("t037 aggregate memory budget");
}

fn main() {
    if wrt::dispatch_memory_worker(wtime_thread) { return; }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    require(wrt::engine_init(eng,wtype::config_all_phase3()));
    var views = wrt::MemoryViews {};
    let e = wrt::with_view_store(eng,views) { s,v => suite(eng,s,v) };
    require(e);
    require(wrt::close_memory_views(views));
    var other_pool = wdec::Module {};
    var other = wrt::Engine { pool: other_pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_store_memory_bytes = 131072;
    require(wrt::engine_init(other,cfg));
    let budget = wrt::with_view_store(other,views) { s,v => aggregate(s,v) };
    require(budget);
    require(wrt::close_memory_views(views));
}
