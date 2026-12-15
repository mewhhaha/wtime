namespace wwasi;

import os;
import binary;
import runtime.view_io;
import wasi.native;

// The registry is shared by Linux worker Stores. Each owner and waker
// holds one reference. Borrow handles only while that reference is live.
struct OsReactor { address: i64 = 0, }
struct ReactorWaker { address: i64 = 0, }
struct ReactorEvent {
    token: u64,
    readable: bool,
    writable: bool,
    hangup: bool,
    error: bool,
}

const REACTOR_EMPTY: u32 = 0;
const REACTOR_READABLE: u32 = 1;
const REACTOR_WRITABLE: u32 = 2;
const REACTOR_BOTH: u32 = 3;
const REACTOR_MAX_USER: u64 = 0xfffffffffffffffe;
const WAKE_ID: u64 = 0xffffffffffffffff;

fn interest_readable(interest: u32) -> bool {
    return (interest & REACTOR_READABLE) != 0;
}

fn interest_writable(interest: u32) -> bool {
    return (interest & REACTOR_WRITABLE) != 0;
}

// epoll_wait takes a signed millisecond timeout. Round up without
// overflowing the nanosecond value and recheck long deadlines on wake.
fn duration_to_poll_ms(ns: u64) -> i64 {
    if ns == 0 { return 0; }
    let ms = 1+(ns-1)/1000000;
    return if ms > 2147483647 { 2147483647 } else { ms as i64 };
}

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

fn reactor_lock(p: i64, off: u64 = 0) {
    while wrt::view_atomic(p,off,8,8,0,1) != 0 { sleep_ms(1); }
}

fn reactor_call(op: i64, fd: i64 = 0) -> i64 {
    var empty: u8[0] = [];
    return native_reactor(op,0,fd,0,empty);
}

fn reactor_ctl(ep: i64, op: i64, fd: i64, interest: u32, id: u64) -> i64 {
    var event: u8[>..] = [];
    var mask: u32 = 0;
    if interest_readable(interest) { mask |= 0x2001; } // EPOLLRDHUP | EPOLLIN
    if interest_writable(interest) { mask |= 4; }
    binary::write_u32le(event,mask);
    binary::write_u64le(event,id);
    return native_reactor(4,ep,fd,op,event);
}

fn reactor_new() -> OsReactor,i64 {
    if wrt::view_io(15,0,0,0) <= 0 { return OsReactor {},-38; }
    let ep = reactor_call(0);
    if ep < 0 { return OsReactor {},ep; }
    let fd = reactor_call(1);
    var result = fd;
    if fd >= 0 { result = reactor_ctl(ep,1,fd,REACTOR_READABLE,WAKE_ID); }
    if result == 0 {
        let p = native_store_heap(REACTOR_BYTES);
        if p > 0 {
            reactor_store(p,16,1);
            reactor_store(p,32,ep as u64);
            reactor_store(p,40,fd as u64);
            return OsReactor { p },0;
        }
        result = -12;
    }
    let _ = native_ctl(ep,0,0);
    if fd >= 0 { let _ = native_ctl(fd,0,0); }
    return OsReactor {},result;
}

fn reactor_clone(r: OsReactor) -> OsReactor {
    if r.address > 0 { let _ = wrt::view_atomic(r.address,16,8,2,1,0); }
    return r;
}

fn reactor_waker(r: OsReactor) -> ReactorWaker {
    return waker_clone(ReactorWaker { r.address });
}

fn waker_clone(w: ReactorWaker) -> ReactorWaker {
    if w.address > 0 { let _ = wrt::view_atomic(w.address,24,8,2,1,0); }
    return w;
}

fn reactor_wake(w: ReactorWaker) -> i64 {
    let p = w.address;
    if p == 0 { return 0; }
    reactor_lock(p);
    var rc: i64 = 0;
    if reactor_load(p,16) != 0 && reactor_load(p,80) == 0 {
        rc = reactor_call(6,reactor_load(p,40) as i64);
        if rc == 0 { reactor_store(p,80,1); }
    }
    reactor_store(p,0,0);
    return rc;
}

fn waker_close(w: ReactorWaker&) {
    let p = w.address;
    if p == 0 { return; }
    w.address = 0;
    reactor_lock(p);
    let last = wrt::view_atomic(p,24,8,3,1,0) == 1;
    if last && reactor_load(p,16) == 0 { let _ = native_store_release(p,REACTOR_BYTES); }
    else { reactor_store(p,0,0); }
}

fn reactor_close(r: OsReactor&) {
    let p = r.address;
    if p == 0 { return; }
    r.address = 0;
    reactor_lock(p);
    if wrt::view_atomic(p,16,8,3,1,0) == 1 {
        let _ = native_ctl(reactor_load(p,32) as i64,0,0);
        let _ = native_ctl(reactor_load(p,40) as i64,0,0);
        let table = reactor_load(p,48) as i64;
        if table != 0 {
            for i in reactor_load(p,56) as i64 {
                let slot = (i as u64)*ENTRY_BYTES;
                if reactor_load(table,slot) != 0 { let _ = native_ctl(reactor_load(table,slot+8) as i64,0,0); }
            }
            let _ = native_store_release(table,(reactor_load(p,64)*ENTRY_BYTES) as i64);
        }
        if reactor_load(p,24) == 0 { let _ = native_store_release(p,REACTOR_BYTES); return; }
    }
    reactor_store(p,0,0);
}

// Each slot holds the original fd plus one (zero means vacant), a
// close-on-exec duplicate, the user's full token, and the current kernel
// registration ID. Zero ID means registered with empty interests.
fn reactor_reserve(p: i64) -> i64 {
    let old = reactor_load(p,64);
    let cap = if old == 0 { 64 as u64 } else { old*2 };
    if cap*ENTRY_BYTES > 4294967296 { return -12; }
    let table = native_store_heap((cap*ENTRY_BYTES) as i64);
    if table <= 0 { return -12; }
    if old > 0 {
        let from = reactor_load(p,48) as i64;
        for i in (old*4) as i64 {
            let at = (i as u64)*8;
            reactor_store(table,at,reactor_load(from,at));
        }
        let _ = native_store_release(from,(old*ENTRY_BYTES) as i64);
    }
    reactor_store(p,48,table as u64);
    reactor_store(p,64,cap);
    return table;
}

fn reactor_change(p: i64, fd: i64, token: u64, interest: u32, update: bool) -> i64 {
    var table = reactor_load(p,48) as i64;
    let used = reactor_load(p,56);
    var index = used;
    var found = false;
    for i in used as i64 {
        let key = reactor_load(table,(i as u64)*ENTRY_BYTES);
        if key == 0 && index == used { index = i as u64; }
        if key == (fd as u64)+1 { index = i as u64; found = true; break; }
    }
    if update && !found { return -2; }
    if !update && found { return -17; }
    if index == reactor_load(p,64) {
        table = reactor_reserve(p);
        if table < 0 { return table; }
    }
    let slot = index*ENTRY_BYTES;
    let dup = if found { reactor_load(table,slot+8) as i64 } else { reactor_call(2,fd) };
    if dup < 0 { return dup; }
    let armed = found && reactor_load(table,slot+24) != 0;
    let generation = (reactor_load(p,72)+1)&0xffffffff;
    let id = if interest == REACTOR_EMPTY { 0 as u64 } else { (generation<<32) | (index+1) };
    var rc: i64 = 0;
    if armed || id != 0 {
        let op: i64 = if !armed { 1 } else if id == 0 { 2 } else { 3 };
        rc = reactor_ctl(reactor_load(p,32) as i64,op,dup,interest,id);
    } else if found { rc = reactor_call(3,fd); }
    if rc < 0 {
        if !found { let _ = native_ctl(dup,0,0); }
        return rc;
    }
    reactor_store(p,72,generation);
    reactor_store(table,slot,(fd as u64)+1);
    reactor_store(table,slot+8,dup as u64);
    reactor_store(table,slot+16,token);
    reactor_store(table,slot+24,id);
    if index == used { reactor_store(p,56,used+1); }
    return 0;
}

fn reactor_register(r: OsReactor, fd: i64, token: u64, interest: u32, update: bool = false) -> i64 {
    if fd < 0 || fd > 2147483647 || token == WAKE_ID || interest > REACTOR_BOTH { return -22; }
    if r.address == 0 { return -9; }
    reactor_lock(r.address);
    let rc = reactor_change(r.address,fd,token,interest,update);
    reactor_store(r.address,0,0);
    return rc;
}

fn reactor_reregister(r: OsReactor, fd: i64, token: u64, interest: u32) -> i64 {
    return reactor_register(r,fd,token,interest,true);
}

fn reactor_remove(p: i64, fd: i64, token: u64) -> i64 {
    if p == 0 { return -9; }
    reactor_lock(p);
    let table = reactor_load(p,48) as i64;
    var first: i64 = 0;
    for i in reactor_load(p,56) as i64 {
        let slot = (i as u64)*ENTRY_BYTES;
        let key = reactor_load(table,slot);
        if key == 0 { continue; }
        if fd < 0 {
            if reactor_load(table,slot+16) != token { continue; }
        } else if key != (fd as u64)+1 { continue; }
        let dup = reactor_load(table,slot+8) as i64;
        if reactor_load(table,slot+24) != 0 {
            let rc = reactor_ctl(reactor_load(p,32) as i64,2,dup,0,0);
            if first == 0 && rc < 0 && rc != -2 && rc != -9 { first = rc; }
        }
        let _ = native_ctl(dup,0,0);
        reactor_store(table,slot,0);
        reactor_store(table,slot+24,0);
    }
    reactor_store(p,0,0);
    return first;
}

fn reactor_deregister(r: OsReactor, fd: i64) -> i64 {
    if fd < 0 || fd > 2147483647 { return -22; }
    return reactor_remove(r.address,fd,0);
}

fn reactor_deregister_token(r: OsReactor, token: u64) -> i64 {
    if token == WAKE_ID { return -22; }
    return reactor_remove(r.address,-1,token);
}

// Recheck the generation under the registry lock. A peer can remove a
// watch or change its token while epoll_wait is returning to this Store.
fn reactor_collect(p: i64, events: ReactorEvent[>..]&, buf: const u8[:]) -> i64,bool {
    reactor_lock(p);
    let table = reactor_load(p,48) as i64;
    var wake = false;
    for i in (buf.len/12) {
        let bits,_ = binary::read_u32le(buf,12*i);
        let id = binary::u64le(buf,12*i+4);
        if id == WAKE_ID { wake = true; continue; }
        let index = id & 0xffffffff;
        if index == 0 || index > reactor_load(p,56) { continue; }
        let slot = (index-1)*ENTRY_BYTES;
        if reactor_load(table,slot+24) != id { continue; }
        events.push(ReactorEvent { reactor_load(table,slot+16),
            (bits&1)!=0, (bits&4)!=0, (bits&0x2010)!=0, (bits&8)!=0 });
    }
    var rc: i64 = 0;
    if wake {
        rc = reactor_call(7,reactor_load(p,40) as i64);
        if rc == 0 { reactor_store(p,80,0); }
    }
    reactor_store(p,0,0);
    return rc,wake;
}

fn reactor_wait(p: i64, events: ReactorEvent[>..]&, timeout_ns: i64) -> i64 {
    let ep = reactor_load(p,32) as i64;
    var batch = (reactor_load(p,56) as i64)+1;
    if batch < 64 { batch = 64; }
    if batch > 4096 { batch = 4096; }
    var buf: u8[>..] = [];
    buf.resize(batch*12,0);
    let start = clock_ns();
    var first = true;
    loop {
        var ms: i64 = -1;
        if timeout_ns >= 0 {
            let elapsed = clock_ns()-start;
            if elapsed >= timeout_ns {
                if !first { return 0; }
                ms = 0;
            } else {
                ms = duration_to_poll_ms((timeout_ns-elapsed) as u64);
            }
        }
        first = false;
        let n = native_reactor(5,ep,0,ms,buf);
        if n == -4 || (n == 0 && ms == 2147483647) { continue; }
        if n <= 0 { return n; }
        let rc,wake = reactor_collect(p,events,buf[..12*n]);
        if rc < 0 { return rc; }
        if wake || events.len != 0 { return events.len; }
    }
}

// One waiter drains the eventfd at a time. Registration changes and
// wakeups can proceed while that waiter is blocked in the kernel.
fn reactor_poll(r: OsReactor, events: ReactorEvent[>..]&, timeout_ns: i64 = -1) -> i64 {
    events.clear();
    let p = r.address;
    if p == 0 { return -9; }
    reactor_lock(p,8);
    let rc = reactor_wait(p,events,timeout_ns);
    reactor_store(p,8,0);
    return rc;
}
