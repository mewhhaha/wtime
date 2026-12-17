namespace wwasi;

import std;
import binary;
import platform.call;
import platform.files;
import tls.openssl;
import wasi.native;
import wasi.network_platform;
import wasi.socket_io;

fn tls_address(bytes: const u8[:]) -> i64 { return wosapi::address(bytes); }

fn tls_call(a: i64, b: i64, c: i64, d: i64, e: i64, slot: i64) -> i64 {
    // Darwin suppresses SIGPIPE per socket. Winsock has no such signal.
    if slot == -1 { return 0; }
    if slot < 0 || slot > wtssl::REJECT_PASSWORD { return -1; }
    let arg = if slot == wtssl::SSL_set_fd { net_handle(b) } else { b };
    return wosapi::call(wtssl::TOOL_SLOT+slot,a,arg,c,d,e);
}

// Winsock has no socketpair. Bind both ends exclusively on loopback and
// compare the completed connection's local and peer addresses before
// making either socket available to the HTTP relay.
fn tls_bind_local(fd: i64, addr: u8[:]) -> bool {
    var on: u8[4] = [1,0,0,0];
    if wosapi::call(NET_SETOPT,net_handle(fd),65535,0xfffffffb,wosapi::address(on),4) != 0 { return false; }
    addr[0] = 2;
    addr[4] = 127;
    addr[7] = 1;
    return native_socket(1,fd,0,addr) == 0 && native_socket(5,fd,0,addr) == 0;
}

fn tls_peer(listener: i64, local: i64) -> i64 {
    var dest: u8[28] = [0;28];
    var source: u8[28] = [0;28];
    if !tls_bind_local(listener,dest) || !tls_bind_local(local,source) ||
       native_socket(3,listener,1,dest) < 0 { return -1; }
    let rc = native_socket(2,local,0,dest);
    if rc != 0 && rc != -115 { return -1; }
    if wait_socket(listener,1,1000) <= 0 { return -1; }
    var addr: u8[28] = [0;28];
    let peer = native_socket(4,listener,0,addr);
    if peer < 0 { return -1; }
    if addr[..8] != source[..8] || native_socket(6,local,0,addr) != 0 || addr[..8] != dest[..8] {
        let _ = native_ctl(peer,0,0);
        return -1;
    }
    return peer;
}

fn tls_pair(pair: u8[:]) -> i64 {
    if pair.len != 8 { return -1; }
    if !DESK_WIN {
        if wosapi::call(wosapi::DARWIN_socketpair,1,1,0,wosapi::address(pair)) != 0 { return -1; }
        let a = net_accept(binary::u32le(pair,0));
        let b = net_accept(binary::u32le(pair,4));
        if a >= 0 && b >= 0 { return 0; }
        if a >= 0 { let _ = native_ctl(a,0,0); }
        if b >= 0 { let _ = native_ctl(b,0,0); }
        return -1;
    }
    let listener = net_create(2,1);
    if listener < 0 { return -1; }
    let local = net_create(2,1);
    let peer = if local < 0 { -1 } else { tls_peer(listener,local) };
    let _ = native_ctl(listener,0,0);
    if peer < 0 {
        if local >= 0 { let _ = native_ctl(local,0,0); }
        return -1;
    }
    for i in 4 {
        pair[i] = (local>>(i*8)) as! u8;
        pair[4+i] = (peer>>(i*8)) as! u8;
    }
    return 0;
}
