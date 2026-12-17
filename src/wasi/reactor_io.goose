namespace wwasi;

import os;
import binary;
import runtime.view_io;
import wasi.native;

const DESKTOP_POLL = false;
// Registry lock, poll lock, owners, wakers, epoll fd, eventfd,
// registration array, high water mark, capacity, generation, pending.
const REACTOR_BYTES: i64 = 88;
const ENTRY_BYTES: u64 = 32;

fn reactor_load(p: i64, off: u64) -> u64 {
    return wrt::view_atomic(p,off,8,0,0,0);
}

fn reactor_store(p: i64, off: u64, value: u64) {
    let _ = wrt::view_atomic(p,off,8,1,value,0);
}

// Shared registries use the first word as an inline lock on Linux.
fn registry_init(p: i64) -> bool { return true; }
fn registry_destroy(p: i64) {}

fn reactor_lock(p: i64, off: u64 = 0) {
    while wrt::view_atomic(p,off,8,8,0,1) != 0 { sleep_ms(1); }
}

fn reactor_call(op: i64, fd: i64 = 0) -> i64 {
    var empty: u8[0] = [];
    return native_reactor(op,0,fd,0,empty);
}

fn reactor_ctl(p: i64, op: i64, fd: i64, interest: u32, id: u64) -> i64 {
    var event: u8[>..] = [];
    var mask: u32 = 0;
    if (interest&1) != 0 { mask |= 0x2001; } // EPOLLRDHUP | EPOLLIN
    if (interest&2) != 0 { mask |= 4; }
    binary::write_u32le(event,mask);
    binary::write_u64le(event,id);
    return native_reactor(4,reactor_load(p,32) as i64,fd,op,event);
}

fn reactor_unlock(p: i64, off: u64 = 0) { reactor_store(p,off,0); }

fn reactor_retain(p: i64, off: u64) {
    let _ = wrt::view_atomic(p,off,8,2,1,0);
}

fn reactor_last(p: i64, off: u64) -> bool {
    return wrt::view_atomic(p,off,8,3,1,0) == 1;
}

fn reactor_destroy(p: i64) {
    let _ = native_store_release(p,REACTOR_BYTES);
}

fn reactor_batch(p: i64, ms: i64, data: u8[:]) -> i64 {
    return native_reactor(5,reactor_load(p,32) as i64,0,ms,data);
}

fn reactor_open() -> i64,i64 {
    if wrt::view_io(15,0,0,0) <= 0 { return 0,-38; }
    let ep = reactor_call(0);
    if ep < 0 { return 0,ep; }
    let fd = reactor_call(1);
    var result = fd;
    if fd >= 0 {
        var event: u8[>..] = [];
        binary::write_u32le(event,0x2001);
        binary::write_u64le(event,0xffffffffffffffff);
        result = native_reactor(4,ep,fd,1,event);
    }
    if result == 0 {
        let p = native_store_heap(REACTOR_BYTES);
        if p > 0 {
            reactor_store(p,16,1);
            reactor_store(p,32,ep as u64);
            reactor_store(p,40,fd as u64);
            return p,0;
        }
        result = -12;
    }
    let _ = native_ctl(ep,0,0);
    if fd >= 0 { let _ = native_ctl(fd,0,0); }
    return 0,result;
}
