namespace wwasi;

import os;
import std;
import types.error;
import types.features;
import runtime.budget;
import runtime.store;
import runtime.memory_views;
import runtime.view_io;
import wasi.native;
import wasi.thread_ids;

// Borrowed by the embedding for the duration of with_wasi_threads.
// Workers have separate Stores. The owner pins the shared memory and
// this registry until every thread created by the group has exited.
struct WasiThreadsCtx {
    address: i64,
    child: bool = false,
}

struct WasiThreadsConfig {
    max_threads: u32 = 16,
    has_child_fuel: bool = false,
    child_fuel: u64 = 0,
    second: wrt::ShareableMemory = wrt::ShareableMemory {},
}

struct WasiThreadError {
    tid: u32 = 0,
    message: u8[..256] = "",
}

struct WasiThreadTermination {
    exited: bool = false,
    code: u32 = 0,
    thread: WasiThreadError = WasiThreadError {},
}

const THREAD_JOB: i64 = 0x57544852;
const THREAD_HEADER: u64 = 400;
const THREAD_SLOT: u64 = 32;
const THREAD_STOP: u64 = 72;

// Header words: registry lock, capacity, memory base, last TID, number
// of occupied slots, failures, spawns, fuel enabled and fuel. The
// termination record at 72 contains reason, taken, TID, status, message
// length and up to 256 message bytes.
// The second memory base at 368 precedes the descriptor table pointer,
// preopen name pointer and length at 376..400.
// Slot words: Linux control
// address, initialization acknowledgement, packed TID and start argument,
// and the address of the owning registry.
// A reserved slot has control = 1 until the spawner publishes a handle.
fn group_read(ctx: WasiThreadsCtx, offset: u64) -> u64 {
    return wrt::view_atomic(ctx.address,offset,8,0,0,0);
}

fn group_write(ctx: WasiThreadsCtx, offset: u64, value: u64) {
    let _ = wrt::view_atomic(ctx.address,offset,8,1,value,0);
}

fn lock_group(ctx: WasiThreadsCtx) {
    while wrt::view_atomic(ctx.address,0,8,8,0,1) != 0 { sleep_ms(1); }
}

fn is_terminated(ctx: WasiThreadsCtx) -> bool {
    return group_read(ctx,THREAD_STOP) != 0;
}

// Only the initiating failure is reported. The parent and siblings
// observe the same stop word during execution and while parked. Publish
// it last, after copying everything needed from the terminating Store.
fn terminate_locked(ctx: WasiThreadsCtx, tid: u64, message: const u8[:], exited: bool = false, code: u32 = 0) {
    if is_terminated(ctx) { return; }
    group_write(ctx,88,tid);
    group_write(ctx,96,code);
    var buf: u8[256] = [0;256];
    let len = if message.len < 256 { message.len } else { 256 };
    for i in len { buf[i] = message[i]; }
    if native_store_sync_page(buf[..len],ctx.address+112,1) == 0 {
        group_write(ctx,104,len as u64);
    }
    if !exited || code != 0 { group_write(ctx,40,1); }
    group_write(ctx,THREAD_STOP,if exited { 2 } else { 1 });
}

fn thread_exit(ctx: WasiThreadsCtx, tid: u32, code: u32) {
    var msg: u8[>..] = [];
    format(msg,"wasi proc_exit: ",code);
    lock_group(ctx);
    terminate_locked(ctx,tid,msg,true,code);
    group_write(ctx,0,0);
}

fn primary_error(ctx: WasiThreadsCtx) -> WasiThreadError {
    var err = WasiThreadError { tid: group_read(ctx,88) as u32, .. };
    var buf: u8[256] = [0;256];
    let len = group_read(ctx,104) as i64;
    if native_store_sync_page(buf[..len],ctx.address+112,0) == 0 { err.message.append(buf[..len]); }
    return err;
}

fn recorded_error(ctx: WasiThreadsCtx, index: u64) -> WasiThreadError,bool {
    if index >= group_read(ctx,40) { return WasiThreadError {},false; }
    return primary_error(ctx),true;
}

fn take_termination(ctx: WasiThreadsCtx) -> WasiThreadTermination,bool {
    let reason = group_read(ctx,THREAD_STOP);
    if reason == 0 || wrt::view_atomic(ctx.address,80,8,8,0,1) != 0 {
        return WasiThreadTermination {},false;
    }
    return WasiThreadTermination { reason == 2,group_read(ctx,96) as u32,primary_error(ctx) },true;
}

fn init_thread_store(ctx: WasiThreadsCtx, eng: wrt::Engine&, s: wrt::Store&, cfg: wtype::Config) -> wtype::Error {
    let e = wrt::init_memory_worker(eng,s,cfg);
    if !wtype::err_is_ok(e) { return e; }
    s.group_interrupt = ctx.address+(THREAD_STOP as i64);
    if group_read(ctx,56) != 0 {
        wrt::set_execution_limits(s,wrt::ExecutionLimits { has_fuel: true,fuel: group_read(ctx,64), .. });
    }
    return e;
}

// Reap only workers whose kernel TID has cleared. Keep the handle in
// the locked slot through reclamation, so another joiner cannot return
// before teardown or join the same worker twice.
fn reap_group(ctx: WasiThreadsCtx) {
    let limit = group_read(ctx,8) as i64;
    var remaining = group_read(ctx,32);
    for i in limit {
        if remaining == 0 { break; }
        let slot = THREAD_HEADER + THREAD_SLOT*(i as u64);
        let control = group_read(ctx,slot) as i64;
        if control == 0 { continue; }
        remaining -= 1;
        if control <= 1 || wrt::view_atomic(control,0,4,0,0,0) != 0 { continue; }
        if wrt::view_join(control) != 0 {
            terminate_locked(ctx,group_read(ctx,slot+16)>>32,"WASI worker failed");
        }
        group_write(ctx,slot,0);
        group_write(ctx,32,group_read(ctx,32)-1);
    }
}

fn spawned_count(ctx: WasiThreadsCtx) -> u64 {
    return group_read(ctx,48);
}

fn active_threads(ctx: WasiThreadsCtx) -> u64 {
    lock_group(ctx);
    reap_group(ctx);
    let count = group_read(ctx,32);
    group_write(ctx,0,0);
    return count;
}

fn worker_owner() -> i64 {
    if wrt::view_io(13,0,1,0) != THREAD_JOB { return 0; }
    let slot = wrt::view_io(13,0,2,0);
    return wrt::view_atomic(slot,24,8,0,0,0) as i64;
}

// Check the executing thread as well as the handle. A worker can obtain
// the owner's handle from a host callback and must never wait for itself.
fn join_all_threads(ctx: WasiThreadsCtx) -> u64 {
    if ctx.child || worker_owner() == ctx.address { return group_read(ctx,40); }
    while active_threads(ctx) != 0 { sleep_ms(1); }
    return group_read(ctx,40);
}

fn spawn_thread(ctx: WasiThreadsCtx, arg: u32) -> u32 {
    lock_group(ctx);
    reap_group(ctx);
    let limit = group_read(ctx,8);
    let live = group_read(ctx,32);
    if is_terminated(ctx) || live >= limit {
        group_write(ctx,0,0);
        return 0xffffffff;
    }
    let id = choose_thread_id(group_read(ctx,24),live,THREAD_ID_MAX) { candidate =>
        var remaining = live;
        var found = false;
        for i in limit as i64 {
            if remaining == 0 { break; }
            let at = THREAD_HEADER + THREAD_SLOT*(i as u64);
            if group_read(ctx,at) == 0 { continue; }
            remaining -= 1;
            if (group_read(ctx,at+16)>>32) == candidate { found = true; break; }
        }
        found
    };
    if id == 0 {
        group_write(ctx,0,0);
        return 0xffffffff;
    }
    var slot = THREAD_HEADER;
    while group_read(ctx,slot) != 0 { slot += THREAD_SLOT; }
    group_write(ctx,slot,1);
    group_write(ctx,slot+8,0);
    group_write(ctx,slot+16,(id<<32) | (arg as u64));
    group_write(ctx,slot+24,ctx.address as u64);
    group_write(ctx,24,id);
    group_write(ctx,32,group_read(ctx,32)+1);
    group_write(ctx,0,0);

    // Instantiation can itself call the linker. Never hold the registry
    // lock across guest startup. Joiners still see the reservation.
    let control = wrt::view_spawn(THREAD_JOB,ctx.address+(slot as i64),group_read(ctx,16) as i64,group_read(ctx,368) as i64);
    if control > 0 {
        while group_read(ctx,slot+8) == 0 && wrt::view_atomic(control,0,4,0,0,0) != 0 { sleep_ms(1); }
        if group_read(ctx,slot+8) != 0 {
            let _ = wrt::view_atomic(ctx.address,48,8,2,1,0);
            group_write(ctx,slot,control as u64);
            return id as u32;
        }
        let _ = wrt::view_join(control);
    }
    lock_group(ctx);
    group_write(ctx,slot,0);
    group_write(ctx,32,group_read(ctx,32)-1);
    group_write(ctx,0,0);
    return 0xffffffff;
}

// Call after successful instantiation, just before wasi_thread_start.
fn thread_ready(ctx: WasiThreadsCtx) {
    if ctx.child && worker_owner() == ctx.address {
        let _ = wrt::view_atomic(wrt::view_io(13,0,2,0),8,8,1,1,0);
    }
}

fn dispatch_wasi_thread<Run>() -> bool {
    let owner = worker_owner();
    if owner == 0 { return false; }
    let ctx = WasiThreadsCtx { owner,true };
    return wrt::dispatch_memory_worker() { job,slot =>
        let _ = job;
        let args = wrt::view_atomic(slot,16,8,0,0,0);
        let e = Run(ctx,(args>>32) as u32,args as! u32);
        if !wtype::err_is_ok(e) && wrt::view_atomic(slot,8,8,0,0,0) != 0 {
            lock_group(ctx);
            terminate_locked(ctx,args>>32,e.msg);
            group_write(ctx,0,0);
        }
        0 as i64
    };
}

fn with_wasi_threads<Run>(s: wrt::Store&, views: wrt::MemoryViews&, memory: wrt::ShareableMemory,
                          config: WasiThreadsConfig) -> wtype::Error {
    let err = wrt::sync_shared_memory(s,views,memory);
    if !wtype::err_is_ok(err) { return err; }
    var second: u64 = 0;
    if config.second.owner.store != 0 {
        let other = wrt::sync_shared_memory(s,views,config.second);
        if !wtype::err_is_ok(other) { return other; }
        second = s.mems[config.second.owner.addr].view_base as u64;
    }
    // view_atomic accepts a 32-bit offset. Reserve virtual space once
    // and touch only slots reached by actual concurrent spawns.
    let bytes = THREAD_HEADER+THREAD_SLOT*(config.max_threads as u64);
    if bytes > 4294967296 { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"thread registry too large"); }
    let address = native_store_heap(bytes as i64);
    if address <= 0 { return wtype::err_new(wtype::ErrorKind.Host,"native thread registry unavailable"); }
    let ctx = WasiThreadsCtx { address,false };
    group_write(ctx,8,config.max_threads);
    group_write(ctx,368,second);
    group_write(ctx,56,if config.has_child_fuel { 1 } else { 0 });
    group_write(ctx,64,config.child_fuel);
    group_write(ctx,16,s.mems[memory.owner.addr].view_base as u64);
    let previous = s.group_interrupt;
    s.group_interrupt = address+(THREAD_STOP as i64);
    views.active_workers += 1;
    Run(ctx);
    let failed = join_all_threads(ctx);
    views.active_workers -= 1;
    s.group_interrupt = previous;
    if group_read(ctx,THREAD_STOP) == 2 {
        s.wasi_exited = true;
        s.wasi_exit_code = group_read(ctx,96) as! i32;
    }
    let first,found = recorded_error(ctx,0);
    let _ = native_store_release(address,bytes as i64);
    if failed != 0 {
        if found { return wtype::err_new(wtype::ErrorKind.Host,first.message); }
        return wtype::err_new(wtype::ErrorKind.Host,"WASI worker failed");
    }
    return wtype::err_ok();
}
