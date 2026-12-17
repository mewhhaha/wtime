namespace wwasi;

import wasi.shutdown;
import wasi.native;
import wasi.reactor_io;
import wasi.http_platform;

// One owner per process. Install and poll on the host's event loop.
// Only the hub and owned flags may cross threads. Stop those users
// before closing and never close from a callback.
struct ShutdownLoop {
    hub: ShutdownHub = ShutdownHub {},
    state: DesktopShutdown = DesktopShutdown {},
    fd: i64 = -1,
}

fn shutdown_loop_open(owner: ShutdownLoop&) -> i64 {
    if owner.fd >= 0 { return -16; }
    let p = native_store_heap(HUB_BYTES);
    if p <= 0 { return -12; }
    if !registry_init(p) {
        let _ = native_store_release(p,HUB_BYTES);
        return -12;
    }
    let fd = desktop_shutdown(owner.state,true);
    if fd < 0 {
        registry_destroy(p);
        let _ = native_store_release(p,HUB_BYTES);
        return fd;
    }
    owner.fd = fd;
    owner.hub = ShutdownHub { p };
    return 0;
}

fn shutdown_loop_poll<Notify>(owner: const ShutdownLoop&, timeout_ms: i64) -> i64 {
    if owner.fd < 0 { return -9; }
    if timeout_ms < -1 || timeout_ms > 2147483647 { return -22; }
    let received = desktop_take_shutdown(owner.fd,timeout_ms);
    if received > 0 { shutdown_deliver(owner.hub,0,Notify); }
    return received;
}

fn shutdown_request<Notify>(signal: ShutdownSignal) {
    if signal.node != 0 { shutdown_deliver(signal.hub,signal.node,Notify); }
}

fn shutdown_loop_close(owner: ShutdownLoop&) -> i64 {
    let p = owner.hub.address;
    if p == 0 { return 0; }
    reactor_lock(p);
    if reactor_load(p,24) != 0 {
        reactor_unlock(p);
        return -16;
    }
    reactor_store(p,48,1);
    reactor_unlock(p);
    desktop_release_shutdown(owner.state,owner.fd);
    registry_destroy(p);
    let _ = native_store_release(p,HUB_BYTES);
    owner.hub.address = 0;
    owner.fd = -1;
    return 0;
}
