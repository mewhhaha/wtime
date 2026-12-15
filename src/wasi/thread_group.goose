namespace wwasi;

import os;
import types.error;
import types.types;
import runtime.store;
import runtime.memory_views;
import runtime.view_io;
import wasi.native;

// Borrowed by the embedding for the duration of with_wasi_threads.
// Workers have separate Stores. The owner pins the shared memory and
// this registry until every thread created by the group has exited.
struct WasiThreadsCtx {
    address: i64,
    child: bool = false,
}

const THREAD_JOB: i64 = 0x57544852;
const THREAD_HEADER: u64 = 56;
const THREAD_SLOT: u64 = 32;

// Header words: registry lock, capacity, memory base, last TID, number
// of occupied slots, failed workers and successful spawns. Slot words: Linux control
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
        if wrt::view_join(control) != 0 { group_write(ctx,40,group_read(ctx,40)+1); }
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
    if ctx.child || worker_owner() == ctx.address { return 0; }
    while active_threads(ctx) != 0 { sleep_ms(1); }
    return group_read(ctx,40);
}

fn spawn_thread(ctx: WasiThreadsCtx, arg: u32) -> u32 {
    lock_group(ctx);
    reap_group(ctx);
    let limit = group_read(ctx,8);
    let id = group_read(ctx,24)+1;
    if group_read(ctx,32) >= limit || id > 0x1fffffff {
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
    let control = wrt::view_spawn(THREAD_JOB,ctx.address+(slot as i64),group_read(ctx,16) as i64,0);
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
        Run(ctx,(args>>32) as u32,args as! u32)
    };
}

fn with_wasi_threads<Run>(s: wrt::Store&, views: wrt::MemoryViews&, memory: wrt::ShareableMemory,
                          max_threads: u32) -> wtype::Error {
    let err = wrt::sync_shared_memory(s,views,memory);
    if !wtype::err_is_ok(err) { return err; }
    // view_atomic accepts a 32-bit offset. Reserve virtual space once
    // and touch only slots reached by actual concurrent spawns.
    let bytes = THREAD_HEADER+THREAD_SLOT*(max_threads as u64);
    if bytes > 4294967296 { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"thread registry too large"); }
    let address = native_store_heap(bytes as i64);
    if address <= 0 { return wtype::err_new(wtype::ErrorKind.Host,"native thread registry unavailable"); }
    let ctx = WasiThreadsCtx { address,false };
    group_write(ctx,8,max_threads);
    group_write(ctx,16,s.mems[memory.owner.addr].view_base as u64);
    views.active_workers += 1;
    Run(ctx);
    let failed = join_all_threads(ctx);
    views.active_workers -= 1;
    let _ = native_store_release(address,bytes as i64);
    if failed != 0 { return wtype::err_new(wtype::ErrorKind.Host,"WASI worker failed"); }
    return wtype::err_ok();
}
