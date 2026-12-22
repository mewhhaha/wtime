namespace wwasi;

import std;
import os;
import binary;
import platform.call;
import platform.files;
import wasi.file_platform;

let DESK_WIN = true;
let DESK_IPV6: u8 = 23;
let NET_BIND = wosapi::WINDOWS_bind;
let NET_CONNECT = wosapi::WINDOWS_connect;
let NET_LISTEN = wosapi::WINDOWS_listen;
let NET_ACCEPT = wosapi::WINDOWS_accept;
let NET_LOCAL = wosapi::WINDOWS_getsockname;
let NET_REMOTE = wosapi::WINDOWS_getpeername;
let NET_SHUTDOWN = wosapi::WINDOWS_shutdown;
let NET_GETOPT = wosapi::WINDOWS_getsockopt;
let NET_SETOPT = wosapi::WINDOWS_setsockopt;
let NET_SEND = wosapi::WINDOWS_sendto;
let NET_RECV = wosapi::WINDOWS_recvfrom;

// A successful startup is held by each live socket and released by
// native_ctl on close, including sockets accepted from a listener.
fn win_start_socket() -> i64 {
    var raw: u8[415] = [0;415];
    let off = win_align_off(raw);
    let state = raw[off..off+408];
    return socket_errno(wosapi::call(wosapi::WINDOWS_WSAStartup,0x202,wosapi::address(state))&0xffffffff);
}

fn net_handle(fd: i64) -> i64 {
    if fd < wosapi::SOCKET_TAG || fd > 0x7fffffff { return -1; }
    return fd-wosapi::SOCKET_TAG;
}

fn win_prepare_socket(handle: i64) -> i64 {
    var raw: u8[11] = [0;11];
    let off = win_align_off(raw);
    let on = raw[off..off+4];
    on[0] = 1;
    var rc: i64 = -24;
    if handle >= 0 && handle < wosapi::SOCKET_TAG {
        rc = socket_result(wosapi::call(wosapi::WINDOWS_ioctlsocket,handle,0x8004667e,wosapi::address(on)));
        if rc == 0 { return handle+wosapi::SOCKET_TAG; }
    }
    let _ = wosapi::call(wosapi::WINDOWS_closesocket,handle);
    let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
    return rc;
}

fn net_create(family: i64, kind: i64) -> i64 {
    let rc = win_start_socket();
    if rc < 0 { return rc; }
    let handle = wosapi::call(wosapi::WINDOWS_WSASocketW,family,kind,0,0,0,0x81);
    if handle == -1 {
        let error = socket_result(handle);
        let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
        return error;
    }
    return win_prepare_socket(handle);
}

fn net_accept(handle: i64) -> i64 {
    let rc = win_start_socket();
    if rc < 0 {
        let _ = wosapi::call(wosapi::WINDOWS_closesocket,handle);
        return rc;
    }
    if (wosapi::call(wosapi::WINDOWS_SetHandleInformation,handle,1,0)&0xffffffff) == 0 {
        let _ = wosapi::call(wosapi::WINDOWS_closesocket,handle);
        let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
        return -5;
    }
    return win_prepare_socket(handle);
}

fn win_stream(fd: i64) -> i64 {
    return if fd >= 0 && fd <= 2 { wosapi::call(wosapi::WINDOWS_GetStdHandle,-10-fd) } else { fd };
}

fn net_available(fd: i64, kind: bool) -> i64 {
    let sock = net_handle(fd);
    var raw: u8[11] = [0;11];
    let off = win_align_off(raw);
    let n = raw[off..off+4];
    if sock >= 0 {
        if kind { return 1; }
        let rc = socket_result(wosapi::call(wosapi::WINDOWS_ioctlsocket,sock,0x4004667f,wosapi::address(n)));
        if rc < 0 { return rc; }
    } else {
        let handle = win_stream(fd);
        let ty = wosapi::call(wosapi::WINDOWS_GetFileType,handle)&0xffffffff;
        if kind { return if ty == 3 { 1 } else { 0 }; }
        if ty != 3 { return -22; }
        if (wosapi::call(wosapi::WINDOWS_PeekNamedPipe,handle,0,0,0,wosapi::address(n),0)&0xffffffff) == 0 {
            let code = wosapi::call(wosapi::WINDOWS_GetLastError)&0xffffffff;
            return if code == 109 { -32 } else { -5 };
        }
    }
    return binary::u32le(n,0);
}

fn win_stream_events(fd: i64, events: u8) -> u8 {
    let handle = win_stream(fd);
    if fd >= wosapi::WAIT_EVENT && fd < wosapi::SOCKET_TAG {
        let status = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,fd-wosapi::WAIT_EVENT,0)&0xffffffff;
        return if status == 0 { 1 } else if status == 258 { 0 } else { 32 };
    }
    let kind = wosapi::call(wosapi::WINDOWS_GetFileType,handle)&0xffffffff;
    if kind == 0 { return 32; }
    if (events&4) != 0 { return 4; }
    if kind == 3 {
        let count = net_available(fd,false);
        if count == -32 { return 16; }
        if count < 0 { return 8; }
        return if count == 0 { 0 } else { 1 };
    }
    if kind == 2 && wosapi::call(wosapi::WINDOWS_WaitForSingleObject,handle,0) != 0 { return 0; }
    return 1;
}

// WSAPOLLFD contains a pointer-sized SOCKET and different readiness bits.
// Only send sockets to WSAPoll. For mixed pipe and socket subscriptions
// account for every wait against the original monotonic deadline.
fn net_poll(data: u8[:], timeout: i64) -> i64 {
    if data.len%8 != 0 { return -22; }
    let start = clock_ns();
    var slots: u8[>..] = [];
    var map: i64[>..] = [];
    var mixed = false;
    for i in data.len/8 {
        let at = i*8;
        let fd = binary::u32le(data,at) as i64;
        data[at+6] = 0;
        data[at+7] = 0;
        if fd >= 0x80000000 { continue; }
        let handle = net_handle(fd);
        if handle < 0 { mixed = true; continue; }
        map.push(at);
        binary::write_u64le(slots,handle as u64);
        var flags: u64 = 0;
        if (data[at+4]&1) != 0 { flags |= 0x100; }
        if (data[at+4]&4) != 0 { flags |= 0x10; }
        binary::write_u64le(slots,flags);
    }
    loop {
        var ready: i64 = 0;
        if mixed {
            for i in data.len/8 {
                let at = i*8;
                let fd = binary::u32le(data,at) as i64;
                if fd >= wosapi::SOCKET_TAG { continue; }
                data[at+6] = win_stream_events(fd,data[at+4]);
                if data[at+6] != 0 { ready += 1; }
            }
        }
        let elapsed = (clock_ns()-start)/1000000;
        var wait = if timeout < 0 { -1 } else if elapsed >= timeout { 0 } else { timeout-elapsed };
        if mixed && (wait < 0 || wait > 4) { wait = 4; }
        if ready > 0 { wait = 0; }
        if map.len > 0 {
            let rc = socket_result(wosapi::call(wosapi::WINDOWS_WSAPoll,wosapi::address(slots),map.len,wait));
            if rc < 0 { return rc; }
            if rc > 0 {
                for at,i in map {
                    let flags = binary::u16le(slots,i*16+10);
                    var events: u8 = 0;
                    if (flags&0x300) != 0 { events |= 1; }
                    if (flags&0x10) != 0 { events |= 4; }
                    if (flags&1) != 0 { events |= 8; }
                    if (flags&2) != 0 { events |= 16; }
                    if (flags&4) != 0 { events |= 32; }
                    data[at+6] = events;
                    if events != 0 { ready += 1; }
                }
            }
        } else if wait != 0 {
            let _ = wosapi::call(wosapi::WINDOWS_Sleep,wait);
        }
        if ready > 0 || !mixed || wait == 0 { return ready; }
    }
}

fn reactor_duplicate(fd: i64) -> i64 {
    let pid = wosapi::call(wosapi::WINDOWS_GetCurrentProcessId);
    var raw: u8[635] = [0;635];
    let off = win_align_off(raw);
    let info = raw[off..off+628];
    if (wosapi::call(wosapi::WINDOWS_WSADuplicateSocketW,net_handle(fd),pid,wosapi::address(info))&0xffffffff) != 0 { return -9; }
    if win_start_socket() < 0 { return -24; }
    let socket = wosapi::call(wosapi::WINDOWS_WSASocketW,-1,-1,-1,wosapi::address(info),0,0x81);
    if socket == -1 { let _ = wosapi::call(wosapi::WINDOWS_WSACleanup); return -24; }
    return win_prepare_socket(socket);
}
