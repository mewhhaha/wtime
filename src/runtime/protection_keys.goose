namespace wrt;

import types.error;
import types.types;
import runtime.store;
import runtime.exec;
import runtime.memory_views;
import runtime.view_io;

// A Linux x64 host owns one pool per Engine. Only the creating thread
// manages the kernel keys. Each nonzero key belongs to at most one Store.
struct KeySlot {
    key: i64,
    store: u64 = 0,
}

root struct ProtectionKeys {
    engine: u64 = 0,
    thread: i64 = 0,
    required: bool = false,
    capacity: i64 = 0,
    slots: KeySlot[>..<] = [],
    free: i64[>..<] = [],
}

fn open_protection_keys(eng: const Engine&, pool: ProtectionKeys&, limit: i64, required: bool) -> wtype::Error {
    if eng.engine_id == 0 || pool.engine != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"expected initialized Engine and unused MPK pool");
    }
    let key = view_io(19,0,0,0);
    let active = key > 0 && key <= 15;
    if !active && required {
        return wtype::err_new(wtype::ErrorKind.Host,"memory protection keys (MPK) unavailable or exhausted");
    }
    pool.engine = eng.engine_id;
    pool.thread = view_io(15,0,0,0);
    pool.required = required;
    if active {
        pool.capacity = if limit < 1 { 1 } else if limit > 15 { 15 } else { limit };
        pool.slots.push(KeySlot { key: key, .. });
        pool.free.push(0);
    }
    return wtype::err_ok();
}

// A failed required lease leaves the destination uninitialized. Auto
// fallback uses key zero, which is never handed out by the pool.
fn store_init_with_keys(s: Store&, eng: const Engine&, pool: ProtectionKeys&) -> wtype::Error {
    if pool.engine == 0 || pool.engine != eng.engine_id || pool.thread != view_io(15,0,0,0) || s.store_id != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"expected local MPK pool and fresh Store");
    }
    if pool.free.len == 0 && pool.slots.len < pool.capacity {
        let key = view_io(19,0,0,0);
        if key > 0 && key <= 15 {
            pool.free.push(pool.slots.len);
            pool.slots.push(KeySlot { key: key, .. });
        }
    }
    if pool.free.len == 0 && pool.required {
        return wtype::err_new(wtype::ErrorKind.Host,"memory protection keys (MPK) exhausted: no exclusive protection key available for Store");
    }
    store_init(s,eng);
    if pool.free.len != 0 {
        let i = pool.free.pop();
        pool.slots[i].store = s.store_id;
    }
    return wtype::err_ok();
}

fn store_pkey(s: const Store&, pool: const ProtectionKeys&) -> i64 {
    if s.store_id != 0 && s.engine_id == pool.engine {
        for slot in pool.slots { if slot.store == s.store_id { return slot.key; } }
    }
    return 0;
}

// Release after the Store's last use. Keep the kernel key until the
// pool closes so a replacement Store can reuse the same slot.
fn release_store_key(s: const Store&, pool: ProtectionKeys&) -> wtype::Error {
    if s.store_id != 0 && s.engine_id == pool.engine && pool.thread == view_io(15,0,0,0) {
        for slot,i in pool.slots {
            if slot.store == s.store_id {
                pool.slots[i].store = 0;
                pool.free.push(i);
                return wtype::err_ok();
            }
        }
    }
    return wtype::err_new(wtype::ErrorKind.Host,"no local MPK lease for Store");
}

fn close_protection_keys(pool: ProtectionKeys&) -> wtype::Error {
    if pool.engine == 0 || pool.thread != view_io(15,0,0,0) || pool.free.len != pool.slots.len {
        return wtype::err_new(wtype::ErrorKind.Host,"expected local MPK pool without live leases");
    }
    // A kernel error leaves the unfreed slots available for retry.
    pool.capacity = 0;
    pool.free.clear();
    while pool.slots.len != 0 {
        if view_io(20,0,pool.slots[pool.slots.len-1].key,0) != 0 {
            for i in pool.slots.len { pool.free.push(i); }
            return wtype::err_new(wtype::ErrorKind.Host,"failed to free MPK key");
        }
        let _ = pool.slots.pop();
    }
    pool.engine = 0;
    return wtype::err_ok();
}

// For synchronous guest entry. Carry the saved host mask on the call
// stack so nested calls from a host callback restore their own caller.
struct KeyAccess {
    thread: i64,
    host: i64,
    guest: i64,
}

fn with_guest_keys<Run>(s: const Store&, pool: const ProtectionKeys&) -> wtype::Error {
    let thread = view_io(15,0,0,0);
    if s.store_id == 0 || s.engine_id != pool.engine || thread != pool.thread {
        return wtype::err_new(wtype::ErrorKind.Host,"expected local MPK Store");
    }
    let key = store_pkey(s,pool);
    if key == 0 {
        if pool.required { return wtype::err_new(wtype::ErrorKind.Host,"missing required MPK lease"); }
        return Run(KeyAccess { thread,-1,-1 });
    }
    let host = view_io(21,0,0,0);
    let guest: i64 = 0xfffffffc & ~(3 << (2*key));
    if host < 0 || (host&3) != 0 || view_io(22,0,guest,0) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"cannot enter MPK guest");
    }
    let result = Run(KeyAccess { thread,host,guest });
    if view_io(22,0,host,0) != 0 { return wtype::err_new(wtype::ErrorKind.Host,"cannot restore host protection keys"); }
    return result;
}

fn with_host_keys<Run>(access: KeyAccess) -> wtype::Error {
    if access.host == -1 { return Run(); }
    if access.thread != view_io(15,0,0,0) || view_io(21,0,0,0) != access.guest || view_io(22,0,access.host,0) != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"expected active MPK guest");
    }
    let result = Run();
    if view_io(22,0,access.guest,0) != 0 { return wtype::err_new(wtype::ErrorKind.Host,"cannot restore guest protection keys"); }
    return result;
}

// Keep the lease until every tagged private view has been unmapped.
// Shared memories remain accessible to the Stores that import them.
fn with_keyed_views<Run>(eng: Engine&, pool: ProtectionKeys&) -> wtype::Error {
    var s = Store {};
    let e = store_init_with_keys(s,eng,pool);
    if !wtype::err_is_ok(e) { return e; }
    var views = MemoryViews { private_key: store_pkey(s,pool), owner: s.store_id, running: true, .. };
    let result = Run(eng,s,views,pool);
    views.running = false;
    let closed = close_memory_views(views);
    if !wtype::err_is_ok(closed) { return closed; }
    if store_pkey(s,pool) != 0 {
        let released = release_store_key(s,pool);
        if !wtype::err_is_ok(released) { return released; }
    }
    return result;
}

// Synchronous interpreter calls report traps through RunOutcome. Restore
// the host mask before returning any outcome to the embedder.
fn invoke_with_keys<Host>(eng: Engine&, s: Store&, pool: const ProtectionKeys&, func: u32,
                          args: const wtype::Value[:]) -> RunOutcome {
    var result = RunOutcome {};
    fn guest(access: KeyAccess) -> wtype::Error {
        fn callback(k: u32, id: u32) -> wtype::Error {
            fn host_call() -> wtype::Error { return Host(s,k,id); }
            return with_host_keys(access,host_call);
        }
        result = invoke_func_with_host(eng,s,func,args,callback);
        return wtype::err_ok();
    }
    let guard_result = with_guest_keys(s,pool,guest);
    if !wtype::err_is_ok(guard_result) { return RunOutcome { kind: OutcomeKind.Error, err: guard_result, .. }; }
    return result;
}
