namespace wwasi;

import os;
import runtime.memory_views;
import runtime.view_io;
import wasi.native;
import wasi.reactor;
import wasi.reactor_io;

// A single owner installs and restores process-wide SIGINT and SIGTERM handlers.
struct ShutdownHub { address: i64 = 0, }
struct ShutdownSignal { hub: ShutdownHub, node: i64 = 0, }
struct ShutdownFlag { address: i64 = 0, }

const SHUTDOWN_JOB: i64 = 0x57415353;
const SHUTDOWN_NOTIFY: i64 = 0x5741534e;
const HUB_BYTES: i64 = 72;
const LISTENER_BYTES: i64 = 32;
const FLAG_BYTES: i64 = 24;

// Shared words in a hub: registry lock, reactor, eventfd, list
// head, installing thread, worker, stop request, last callback error,
// dispatcher ready.
// Nodes hold next, flag address, callback token and fired state.
// A flag is reference counted independently of listener lifetime.
fn shutdown_new_flag() -> ShutdownFlag {
    let p = native_store_heap(FLAG_BYTES);
    if p <= 0 { return ShutdownFlag {}; }
    if !registry_init(p) {
        let _ = native_store_release(p,FLAG_BYTES);
        return ShutdownFlag {};
    }
    reactor_store(p,8,1);
    return ShutdownFlag { p };
}

fn shutdown_clone_flag(flag: ShutdownFlag) -> ShutdownFlag {
    if flag.address > 0 { reactor_retain(flag.address,8); }
    return flag;
}

fn shutdown_drop_flag(flag: ShutdownFlag&) {
    let p = flag.address;
    flag.address = 0;
    if p == 0 { return; }
    reactor_lock(p);
    let last = reactor_last(p,8);
    reactor_unlock(p);
    if last {
        registry_destroy(p);
        let _ = native_store_release(p,FLAG_BYTES);
    }
}

fn shutdown_flag_set(flag: ShutdownFlag) -> bool {
    if flag.address == 0 { return false; }
    reactor_lock(flag.address);
    let set = reactor_load(flag.address,16) != 0;
    reactor_unlock(flag.address);
    return set;
}

// The caller owns a reference independent of the listener.
fn shutdown_flag(signal: ShutdownSignal) -> ShutdownFlag {
    if signal.node == 0 { return ShutdownFlag {}; }
    return shutdown_clone_flag(ShutdownFlag { reactor_load(signal.node,8) as i64 });
}

fn shutdown_triggered(signal: ShutdownSignal) -> bool {
    return signal.node != 0 && shutdown_flag_set(ShutdownFlag { reactor_load(signal.node,8) as i64 });
}

// A zero token requests a flag without a callback. The hub retains one
// reference to a supplied flag. Borrowed flags must outlive their use.
fn shutdown_install(hub: ShutdownHub, token: u64 = 0, flag: ShutdownFlag = ShutdownFlag {}) -> ShutdownSignal,i64 {
    let p = hub.address;
    let empty = ShutdownSignal { hub,0 };
    if p == 0 { return empty,-9; }
    let node = native_store_heap(LISTENER_BYTES);
    if node <= 0 { return empty,-12; }
    var held = if flag.address == 0 { shutdown_new_flag() } else { shutdown_clone_flag(flag) };
    if held.address == 0 {
        let _ = native_store_release(node,LISTENER_BYTES);
        return empty,-12;
    }
    reactor_store(node,8,held.address as u64);
    reactor_store(node,16,token);
    reactor_lock(p);
    if reactor_load(p,48) != 0 {
        reactor_unlock(p);
        shutdown_drop_flag(held);
        let _ = native_store_release(node,LISTENER_BYTES);
        return empty,-9;
    }
    reactor_store(node,0,reactor_load(p,24));
    reactor_store(p,24,node as u64);
    reactor_unlock(p);
    return ShutdownSignal { hub,node },0;
}

fn shutdown_drop(signal: ShutdownSignal&) {
    let p = signal.hub.address;
    let node = signal.node;
    if node == 0 { return; }
    signal.node = 0;
    reactor_lock(p);
    var link = p;
    var off: u64 = 24;
    loop {
        let next = reactor_load(link,off) as i64;
        if next == 0 { break; }
        if next == node {
            reactor_store(link,off,reactor_load(next,0));
            var flag = ShutdownFlag { reactor_load(next,8) as i64 };
            shutdown_drop_flag(flag);
            let _ = native_store_release(node,LISTENER_BYTES);
            break;
        }
        link = next;
        off = 0;
    }
    reactor_unlock(p);
}

// Copy tokens while holding the lock, then let callbacks freely install
// and remove listeners. An error in one callback must not skip the rest.
fn shutdown_deliver<Notify>(hub: ShutdownHub, only: i64) {
    let p = hub.address;
    var tokens: u64[>..] = [];
    reactor_lock(p);
    var node = reactor_load(p,24) as i64;
    while node != 0 {
        if only == 0 || node == only {
            let flag = reactor_load(node,8) as i64;
            reactor_lock(flag);
            reactor_store(flag,16,1);
            reactor_unlock(flag);
            if reactor_load(node,24) == 0 {
                reactor_store(node,24,1);
                let token = reactor_load(node,16);
                if token != 0 { tokens.push(token); }
            }
        }
        node = reactor_load(node,0) as i64;
    }
    reactor_unlock(p);
    // The intrusive list starts with the most recent registration.
    for i in tokens.len {
        let rc = Notify(hub,tokens[tokens.len-1-i]);
        if rc != 0 {
            reactor_lock(p);
            reactor_store(p,56,rc as! u64);
            reactor_unlock(p);
        }
    }
}

fn shutdown_fire(hub: ShutdownHub, only: i64) {
    // Join each callback before dispatching the next. A Goose assertion
    // terminates its worker with status -1, leaving the dispatcher alive.
    fn run_callback(owner: ShutdownHub, token: u64) -> i64 {
        let worker = wrt::view_spawn(SHUTDOWN_NOTIFY,owner.address,token as! i64,0);
        return if worker > 0 { wrt::view_join(worker) } else { worker };
    }
    shutdown_deliver(hub,only,run_callback);
}

fn shutdown_trigger(signal: ShutdownSignal) {
    if signal.node != 0 { shutdown_fire(signal.hub,signal.node); }
}

fn shutdown_callback_error(hub: ShutdownHub) -> i64 {
    if hub.address == 0 { return -9; }
    reactor_lock(hub.address);
    let error = reactor_load(hub.address,56) as! i64;
    reactor_unlock(hub.address);
    return error;
}

fn dispatch_shutdown_worker<Notify>() -> bool {
    if wrt::view_io(13,0,0,0) != 1 { return false; }
    let task = wrt::view_io(13,0,1,0);
    if task != SHUTDOWN_JOB && task != SHUTDOWN_NOTIFY { return false; }
    fn run(job: i64, p: i64) -> i64 {
        let hub = ShutdownHub { p };
        if job == SHUTDOWN_NOTIFY {
            return Notify(hub,wrt::view_io(13,0,3,0) as! u64);
        }
        let unblocked = native_shutdown_control(3,reactor_load(p,16) as i64);
        if unblocked < 0 { return unblocked; }
        reactor_store(p,64,1);
        let r = OsReactor { reactor_load(p,8) as i64 };
        var events: ReactorEvent[>..] = [];
        loop {
            let count = reactor_poll(r,events);
            if count < 0 { return count; }
            if reactor_load(p,48) != 0 { return 0; }
            if count != 0 {
                let number = native_shutdown_control(1,reactor_load(p,16) as i64);
                if number < 0 { return number; }
                if number != 0 { shutdown_fire(hub,0); }
            }
        }
    }
    return wrt::dispatch_memory_worker(run);
}

fn shutdown_open() -> ShutdownHub,i64 {
    var r,rc = reactor_new();
    if rc < 0 { return ShutdownHub {},rc; }
    let handle = native_shutdown_control(0,0);
    if handle < 0 { reactor_close(r); return ShutdownHub {},handle; }
    rc = reactor_register(r,handle,0,REACTOR_READABLE);
    if rc == 0 {
        let p = native_store_heap(HUB_BYTES);
        if p > 0 {
            reactor_store(p,8,r.address as u64);
            reactor_store(p,16,handle as u64);
            reactor_store(p,32,wrt::view_io(15,0,0,0) as u64);
            let worker = wrt::view_spawn(SHUTDOWN_JOB,p,0,0);
            if worker > 0 {
                while reactor_load(p,64) == 0 && wrt::view_atomic(worker,0,4,0,0,0) != 0 { sleep_ms(1); }
                if reactor_load(p,64) != 0 {
                    reactor_store(p,40,worker as u64);
                    return ShutdownHub { p },0;
                }
                rc = wrt::view_join(worker);
                if rc >= 0 { rc = -5; }
            } else { rc = worker; }
            let _ = native_store_release(p,HUB_BYTES);
        } else { rc = -12; }
    }
    reactor_close(r);
    let _ = native_shutdown_control(2,handle);
    return ShutdownHub {},rc;
}

// Drop listeners before closing. A callback can remove its own listener.
// Only the owner joins the worker and restores the saved handlers.
fn shutdown_close(hub: ShutdownHub&) -> i64 {
    let p = hub.address;
    if p == 0 { return 0; }
    if reactor_load(p,32) != (wrt::view_io(15,0,0,0) as u64) { return -1; }
    reactor_lock(p);
    if reactor_load(p,24) != 0 {
        reactor_unlock(p);
        return -16;
    }
    reactor_store(p,48,1);
    reactor_unlock(p);
    var r = OsReactor { reactor_load(p,8) as i64 };
    var wake = reactor_waker(r);
    let rc = reactor_wake(wake);
    waker_close(wake);
    if rc < 0 { return rc; }
    let status = wrt::view_join(reactor_load(p,40) as i64);
    reactor_close(r);
    let handle = reactor_load(p,16) as i64;
    let restored = native_shutdown_control(2,handle);
    let _ = native_store_release(p,HUB_BYTES);
    hub.address = 0;
    return if status < 0 { status } else { restored };
}
