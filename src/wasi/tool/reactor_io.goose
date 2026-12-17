namespace wwasi;

import std;
import os;
import binary;
import wasi.native;
import wasi.channel;
import wasi.file_platform;
import wasi.network_platform;
import wasi.pool_platform;
import wasi.store_api;

// Registry and poll locks, owner and waker counts, wake channel pair,
// registration table, used, capacity, generation, user wake, poll armed.
// Poll-based hosts keep the requested interests in a fifth slot word.
const DESKTOP_POLL = true;
const REACTOR_BYTES: i64 = 96;
const ENTRY_BYTES: u64 = 40;

fn reactor_load(p: i64, off: u64) -> u64 {
    var word: u8[8] = [0;8];
    let _ = native_store_sync_page(word,p+(off as i64),0);
    return binary::u64le(word,0);
}

fn reactor_store(p: i64, off: u64, value: u64) {
    var word: u8[8] = [0;8];
    for i in 8 { word[i] = (value>>(i*8)) as! u8; }
    let _ = native_store_sync_page(word,p+(off as i64),1);
}

fn registry_init(p: i64) -> bool {
    let lock = native_pool(-1,1);
    if lock < 0 { return false; }
    reactor_store(p,0,lock as u64);
    return true;
}

fn registry_destroy(p: i64) {
    let _ = close_native_pool(reactor_load(p,0) as i64);
}

fn reactor_lock(p: i64, off: u64 = 0) {
    let lock = reactor_load(p,off) as i64;
    while native_pool(lock,0) == -11 { sleep_ms(1); }
}

fn reactor_unlock(p: i64, off: u64 = 0) {
    let _ = native_pool(reactor_load(p,off) as i64,1);
}

fn reactor_retain(p: i64, off: u64) {
    reactor_lock(p);
    reactor_store(p,off,reactor_load(p,off)+1);
    reactor_unlock(p);
}

// Called under the registry lock.
fn reactor_last(p: i64, off: u64) -> bool {
    let n = reactor_load(p,off);
    reactor_store(p,off,n-1);
    return n == 1;
}

fn reactor_destroy(p: i64) {
    reactor_unlock(p);
    let _ = close_native_pool(reactor_load(p,0) as i64);
    let _ = close_native_pool(reactor_load(p,8) as i64);
    let _ = native_store_release(p,REACTOR_BYTES);
}

fn reactor_open() -> i64,i64 {
    let p = native_store_heap(REACTOR_BYTES);
    if p <= 0 { return 0,-12; }
    let registry = native_pool(-1,1);
    let waiter = native_pool(-1,1);
    var pair: u8[8] = [0;8];
    if registry < 0 || waiter < 0 || stream_pair(pair) < 0 {
        if registry >= 0 { let _ = close_native_pool(registry); }
        if waiter >= 0 { let _ = close_native_pool(waiter); }
        let _ = native_store_release(p,REACTOR_BYTES);
        return 0,-24;
    }
    reactor_store(p,0,registry as u64);
    reactor_store(p,8,waiter as u64);
    reactor_store(p,16,1);
    reactor_store(p,32,binary::u32le(pair,0));
    reactor_store(p,40,binary::u32le(pair,4));
    return p,0;
}

fn reactor_call(op: i64, fd: i64) -> i64 {
    if op == 2 { return reactor_duplicate(fd); }
    // Empty registrations stay in the registry. The poller drains the
    // socket itself while it distinguishes internal and explicit wakes.
    if op == 3 || op == 7 { return 0; }
    if op != 6 { return -22; }
    var n: i64 = -4;
    while n == -4 { n = native_send(fd,[1],""); }
    return if n == 1 || n == -11 { 0 } else { -5 };
}

// A registration change interrupts an outstanding snapshot. Unlike an
// explicit user wake it never completes a poll that has no ready events.
fn reactor_ctl(p: i64, op: i64, fd: i64, interest: u32, id: u64) -> i64 {
    if reactor_load(p,88) == 0 { return 0; }
    let rc = reactor_call(6,reactor_load(p,40) as i64);
    if rc == 0 { reactor_store(p,88,0); }
    return rc;
}

fn reactor_batch(p: i64, ms: i64, data: u8[:]) -> i64 {
    var fds: u8[>..] = [];
    var ids: u64[>..] = [];
    reactor_lock(p);
    let input = reactor_load(p,32) as i64;
    binary::write_u32le(fds,input as u32);
    binary::write_u32le(fds,1);
    let table = reactor_load(p,48) as i64;
    var rc: i64 = 0;
    for i in reactor_load(p,56) as i64 {
        let slot = (i as u64)*ENTRY_BYTES;
        let id = reactor_load(table,slot+24);
        if id == 0 { continue; }
        // Keep the underlying socket alive across concurrent removal.
        // reactor_collect checks the generation before publishing a token.
        let fd = reactor_duplicate(reactor_load(table,slot+8) as i64);
        if fd < 0 { rc = fd; break; }
        let interest = reactor_load(table,slot+32);
        binary::write_u32le(fds,fd as u32);
        binary::write_u32le(fds,((interest&1)|((interest&2)<<1)) as u32);
        ids.push(id);
    }
    reactor_store(p,88,1);
    reactor_unlock(p);
    if rc == 0 { rc = net_poll(fds,ms); }
    reactor_lock(p);
    reactor_store(p,88,0);
    var records: u8[>..] = [];
    if rc > 0 && fds[6] != 0 {
        var buf: u8[32] = [0;32];
        var empty: u8[0] = [];
        loop {
            let got = native_recv(input,buf,empty);
            if got > 0 || got == -4 { continue; }
            if got != -11 { rc = -5; }
            break;
        }
        if reactor_load(p,80) != 0 {
            binary::write_u32le(records,1);
            binary::write_u64le(records,0xffffffffffffffff);
        }
    }
    reactor_unlock(p);
    for id,i in ids {
        let offset = (i+1)*8;
        let _ = native_ctl(binary::u32le(fds,offset) as i64,0,0);
        let bits = fds[offset+6];
        if bits != 0 && records.len+12 <= data.len {
            binary::write_u32le(records,bits);
            binary::write_u64le(records,id);
        }
    }
    if rc <= 0 { return rc; }
    if records.len == 0 { return -4; }
    data[..records.len].move_from(records);
    return records.len/12;
}
