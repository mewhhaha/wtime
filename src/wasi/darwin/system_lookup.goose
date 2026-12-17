namespace wwasi;

import std;
import binary;
import platform.call;
import platform.files;
import wasi.context;
import wasi.native;
import wasi.socket_io;

let SYSTEM_LOOKUP = true;

// DNSServiceProcessResult invokes the native reply synchronously. Its
// context is a private 32-byte header and up to 32 padded sockaddrs.
// Deallocating the service disposes of its socket and all notifications.
fn system_lookup_close(q: DnsLookup&) {
    if q.system_ref != 0 {
        let _ = wosapi::call(wosapi::DARWIN_DNSServiceRefDeallocate,q.system_ref);
        q.system_ref = 0;
        q.tcp = -1;
    }
    if q.system_state != 0 {
        let _ = wosapi::call(wosapi::DARWIN_free,q.system_state);
        q.system_state = 0;
    }
}

fn system_lookup_begin(q: DnsLookup&) -> bool {
    q.system_state = wosapi::call(wosapi::DARWIN_calloc,33,32);
    if q.system_state == 0 { return false; }
    var name: u8[>..] = [];
    name.append(q.host);
    name.push(0);
    var service: u8[8] = [0;8];
    // The private linker installs a fixed callback in argument six.
    // Ask for both IP families on the default interface.
    let rc = wosapi::call(wosapi::DARWIN_DNSServiceGetAddrInfo,wosapi::address(service),
                          0,0,3,wosapi::address(name),0,q.system_state);
    if rc != 0 { return false; }
    q.system_ref = binary::u64le(service,0) as! i64;
    q.tcp = wosapi::call(wosapi::DARWIN_DNSServiceRefSockFD,q.system_ref);
    return q.tcp >= 0;
}

fn system_lookup_step(q: DnsLookup&) -> bool {
    if q.system_state == 0 && !system_lookup_begin(q) { return true; }
    let ready = wait_socket(q.tcp,1,0);
    if ready == 0 || ready == -4 { return false; }
    if ready < 0 || wosapi::call(wosapi::DARWIN_DNSServiceProcessResult,q.system_ref) != 0 { return true; }
    var response: u8[1056] = [0;1056];
    let _ = wosapi::call(wosapi::DARWIN_memcpy,wosapi::address(response),q.system_state,1056);
    let count = binary::u64le(response,0);
    if count > 32 { return true; }
    if count < 32 && (binary::u32le(response,8)&1) != 0 { return false; }
    for i in count as i64 {
        let at = 32+i*32;
        var ip = ResolvedAddress {};
        socket_from_host(ip.addr,response[at..at+28]);
        add_address(q.result,ip);
    }
    return true;
}
