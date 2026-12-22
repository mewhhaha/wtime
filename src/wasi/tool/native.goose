namespace wwasi;

import std;
import binary;
import platform.call;
import platform.files;
import wasi.command_platform;
import wasi.pool_platform;
import wasi.cache_platform;
import wasi.network_platform;
import wasi.http_platform;

let SUPPORTS_RSYNC = false;

// WASI and the HTTP implementation share the same 28-byte address and
// errno representation. Only this boundary knows the host's AF_INET6
// number and the Darwin length byte. Port and IP octets stay in wire order.
fn socket_to_host(data: const u8[:], addr: u8[:]) -> i64 {
    if data.len != 28 || (data[0] != 2 && data[0] != 10) { return -22; }
    let size: u8 = if data[0] == 2 { 16 } else { 28 };
    addr[..].move_from(data);
    let family: u8 = if data[0] == 2 { 2 } else { DESK_IPV6 };
    addr[0] = if DESK_WIN { family } else { size };
    addr[1] = if DESK_WIN { 0 } else { family };
    return size;
}

fn socket_from_host(data: u8[:], addr: const u8[:]) {
    data[..].move_from(addr);
    data[0] = if addr[if DESK_WIN { 0 } else { 1 }] == DESK_IPV6 { 10 } else { 2 };
    data[1] = 0;
}

fn socket_errno(code: i64) -> i64 {
    if code == 0 { return 0; }
    // Winsock uses WSAE* values based on the BSD socket errno table.
    let e = if DESK_WIN && code >= 10000 { code-10000 } else { code };
    if e == 35 { return -11; }
    if e == 36 { return -115; }
    if e == 37 { return -114; }
    if e == 38 { return -88; }
    if e >= 39 && e <= 55 { return -50-e; }
    if e == 56 { return -106; }
    if e == 57 { return -107; }
    if e == 58 { return -108; }
    if e == 59 { return -109; }
    if e == 60 { return -110; }
    if e == 61 { return -111; }
    if e == 64 { return -112; }
    if e == 65 { return -113; }
    if e > 0 && e <= 34 { return -e; }
    return -5;
}

fn socket_result(rc: i64) -> i64 {
    if DESK_WIN {
        if (rc&0xffffffff) != 0xffffffff { return rc&0xffffffff; }
        return socket_errno(wosapi::call(wosapi::WINDOWS_WSAGetLastError)&0xffffffff);
    }
    return if rc >= 0 { rc } else { socket_errno(-1000-rc) };
}

fn native_socket(op: i64, fd: i64, arg: i64, data: u8[:]) -> i64 {
    if op == 0 {
        if (fd != 2 && fd != 10) || (arg != 1 && arg != 2) { return -22; }
        return net_create(if fd == 2 { 2 } else { DESK_IPV6 as i64 },arg);
    }
    if op == 9 { return net_poll(data,arg); }
    if op == 12 || op == 13 { return net_available(fd,op == 13); }
    if op == 16 { return -38; } // Linux resolved has no desktop endpoint.
    let handle = net_handle(fd);
    if handle < 0 { return -9; }
    if op == 3 { return socket_result(wosapi::call(NET_LISTEN,handle,arg)); }
    if op == 7 { return socket_result(wosapi::call(NET_SHUTDOWN,handle,arg)); }
    var raw: u8[55] = [0;55]; // 4 (length) + 4 (value) + 4 (ttl) + 4 pad + 28 (addr) + 7 (align)
    let off = (8 - (wosapi::address(raw) & 7)) & 7;
    let length = raw[off..off+4];
    let value = raw[off+4..off+8];
    let ttl = raw[off+8..off+12];
    let addr = raw[off+16..off+44];
    length[0] = 4;
    if op == 8 || op == 14 || op == 15 {
        let level: i64 = if op == 8 { 65535 } else if op == 14 { 0 } else { 41 };
        let rc = socket_result(wosapi::call(NET_GETOPT,handle,level,if op == 8 { 0x1007 } else { 4 },
            wosapi::address(value),wosapi::address(length)));
        if rc < 0 { return rc; }
        let number = binary::u32le(value,0) as i64;
        return if op == 8 { socket_errno(number) } else { number };
    }
    if op == 10 || op == 11 {
        if arg < 1 || arg > 255 { return -22; }
        ttl[0] = arg as u8;
        return socket_result(wosapi::call(NET_SETOPT,handle,if op == 10 { 0 } else { 41 },4,wosapi::address(ttl),4));
    }
    if data.len != 28 { return -22; }
    if op == 1 || op == 2 {
        let count = socket_to_host(data,addr);
        if count < 0 { return count; }
        let rc = socket_result(wosapi::call(if op == 1 { NET_BIND } else { NET_CONNECT },
                                            handle,wosapi::address(addr),count));
        return if op == 2 && rc == -11 { -115 } else { rc };
    }
    if op < 4 || op > 6 { return -22; }
    length[0] = 28;
    let slot = if op == 4 { NET_ACCEPT } else if op == 5 { NET_LOCAL } else { NET_REMOTE };
    let rc = wosapi::call(slot,handle,wosapi::address(addr),wosapi::address(length));
    let status = socket_result(rc);
    if status < 0 { return status; }
    socket_from_host(data,addr);
    return if op == 4 { net_accept(rc) } else { 0 };
}

fn native_send(fd: i64, data: const u8[:], to: const u8[:]) -> i64 {
    let handle = net_handle(fd);
    if handle < 0 { return -9; }
    if data.len > 0x7fffffff { return -90; }
    var raw: u8[35] = [0;35];
    let off = (8 - (wosapi::address(raw) & 7)) & 7;
    let addr = raw[off..off+28];
    let len = if to.len == 0 { 0 } else { socket_to_host(to,addr) };
    if len < 0 { return len; }
    return socket_result(wosapi::call(NET_SEND,handle,wosapi::address(data),data.len,0,
                          if len == 0 { 0 } else { wosapi::address(addr) },len));
}

fn native_recv(fd: i64, data: u8[:], from: u8[:]) -> i64 {
    let handle = net_handle(fd);
    if handle < 0 { return -9; }
    if from.len != 0 && from.len != 28 { return -22; }
    if data.len > 0x7fffffff { return -90; }
    var raw: u8[39] = [0;39]; // 28 (addr) + 4 (len) + 7 (align)
    let off = (8 - (wosapi::address(raw) & 7)) & 7;
    let addr = raw[off..off+28];
    let len = raw[off+28..off+32];
    len[0] = 28;
    let rc = socket_result(wosapi::call(NET_RECV,handle,wosapi::address(data),data.len,0,
                            if from.len == 0 { 0 } else { wosapi::address(addr) },
                            if from.len == 0 { 0 } else { wosapi::address(len) }));
    if rc >= 0 && from.len == 28 { socket_from_host(from,addr); }
    return rc;
}
fn native_request_worker(pid: i64, channel: u8[:]) -> i64 {
    return desktop_join(pid,false);
}
fn native_shutdown_control(op: i64, handle: i64) -> i64 { return -38; }
fn native_shutdown_fd() -> i64 { return -38; }
fn native_cancel_worker(pid: i64) -> i64 { return desktop_join(pid,true); }
fn native_parallelism() -> i64 { return desktop_parallelism(); }
