namespace wwasi;

import std;
import os;
import binary;
import platform.call;
import platform.files;
import wasi.file_platform;

let DESK_WIN = false;
let DESK_IPV6: u8 = 30;
let NET_BIND = wosapi::DARWIN_bind;
let NET_CONNECT = wosapi::DARWIN_connect;
let NET_LISTEN = wosapi::DARWIN_listen;
let NET_ACCEPT = wosapi::DARWIN_accept;
let NET_LOCAL = wosapi::DARWIN_getsockname;
let NET_REMOTE = wosapi::DARWIN_getpeername;
let NET_SHUTDOWN = wosapi::DARWIN_shutdown;
let NET_GETOPT = wosapi::DARWIN_getsockopt;
let NET_SETOPT = wosapi::DARWIN_setsockopt;
let NET_SEND = wosapi::DARWIN_sendto;
let NET_RECV = wosapi::DARWIN_recvfrom;

fn net_handle(fd: i64) -> i64 { return fd; }

fn net_accept(fd: i64) -> i64 {
    var on: u8[4] = [1,0,0,0];
    // Ensure an accepted connection cannot block the server or raise
    // SIGPIPE if its client abandons the request during a write.
    var rc = wosapi::call(wosapi::DARWIN_fcntl,fd,2,1);
    if rc >= 0 { rc = wosapi::call(wosapi::DARWIN_fcntl,fd,4,4); }
    if rc >= 0 { rc = wosapi::call(NET_SETOPT,fd,65535,0x1022,wosapi::address(on),4); }
    if rc < 0 {
        let _ = native_ctl(fd,0,0);
        return socket_result(rc);
    }
    return fd;
}

fn net_create(family: i64, kind: i64) -> i64 {
    let fd = socket_result(wosapi::call(wosapi::DARWIN_socket,family,kind,0));
    return if fd < 0 { fd } else { net_accept(fd) };
}

fn net_poll(data: u8[:], timeout: i64) -> i64 {
    if data.len%8 != 0 { return -22; }
    return socket_result(wosapi::call(wosapi::DARWIN_poll,wosapi::address(data),data.len/8,timeout));
}

fn net_available(fd: i64, kind: bool) -> i64 {
    if kind {
        var stat: u8[144] = [0;144];
        let rc = native_read(stat,fd,0,3);
        if rc < 0 { return rc; }
        let mode = binary::u32le(stat,24)&0xf000;
        return if mode == 0x1000 || mode == 0xc000 { 1 } else { 0 };
    }
    var n: u8[4] = [0;4];
    let rc = socket_result(wosapi::call(wosapi::DARWIN_ioctl,fd,0x4004667f,wosapi::address(n)));
    return if rc < 0 { rc } else { binary::u32le(n,0) as i64 };
}

fn reactor_duplicate(fd: i64) -> i64 { return native_ctl(fd,1,0); }
