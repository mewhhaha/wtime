namespace wwasi;

import std;
import binary;
import platform.call;
import platform.files;
import platform.metadata;
import wasi.file_platform;
import wasi.network_platform;
import wasi.context;
import wasi.native;

let SYSTEM_LOOKUP = true;

// Reserve one stable block for OVERLAPPED, result and cancel pointers,
// ADDRINFOEXW hints and the UTF-16 name. A poll record refers only to the
// event. No foreign API retains a pointer into a resizable Goose array.
fn system_lookup_begin(q: DnsLookup&) -> bool {
    if win_start_socket() < 0 { return false; }
    let ptr = wosapi::call(wosapi::WINDOWS_VirtualAlloc,0,4096,0x3000,4);
    if ptr == 0 {
        let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
        return false;
    }
    q.system_state = ptr;
    let event = wosapi::call(wosapi::WINDOWS_CreateEventW,0,1,0,0);
    if event <= 0 || event >= wosapi::WAIT_EVENT {
        if event != 0 { let _ = wosapi::call(wosapi::WINDOWS_CloseHandle,event); }
        return false;
    }
    q.tcp = event+wosapi::WAIT_EVENT;
    var state: u8[>..] = [];
    state.resize(128,0);
    file_word(state,24,event as u64);
    state[56] = 1; // SOCK_STREAM
    win_wide(state,q.host);
    binary::write_u16le(state,0);
    let _ = wosapi::call(wosapi::WINDOWS_RtlMoveMemory,ptr,wosapi::address(state),state.len);
    let status = wosapi::call(wosapi::WINDOWS_GetAddrInfoExW,ptr+128,0,0,0,ptr+48,ptr+32,
                              0,ptr,0,ptr+40)&0xffffffff;
    if status == 997 { q.system_ref = 1; return true; } // WSA_IO_PENDING
    return status == 0;
}

fn system_lookup_word(ptr: i64) -> i64 {
    var word: u8[8] = [0;8];
    let _ = wosapi::call(wosapi::WINDOWS_RtlMoveMemory,wosapi::address(word),ptr,8);
    return binary::u64le(word,0) as! i64;
}

fn system_lookup_close(q: DnsLookup&) {
    let ptr = q.system_state;
    if ptr == 0 { return; }
    if q.system_ref != 0 {
        // A cancellation still completes through the supplied event.
        let _ = wosapi::call(wosapi::WINDOWS_GetAddrInfoExCancel,ptr+40);
        let _ = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,q.tcp-wosapi::WAIT_EVENT,0xffffffff);
        q.system_ref = 0;
    }
    let head = system_lookup_word(ptr+32);
    if head != 0 { let _ = wosapi::call(wosapi::WINDOWS_FreeAddrInfoExW,head); }
    if q.tcp >= 0 {
        let _ = wosapi::call(wosapi::WINDOWS_CloseHandle,q.tcp-wosapi::WAIT_EVENT);
        q.tcp = -1;
    }
    let _ = wosapi::call(wosapi::WINDOWS_VirtualFree,ptr,0,0x8000);
    let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
    q.system_state = 0;
}

fn system_lookup_step(q: DnsLookup&) -> bool {
    if q.system_state == 0 && !system_lookup_begin(q) { return true; }
    if q.system_ref != 0 {
        let rc = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,q.tcp-wosapi::WAIT_EVENT,0)&0xffffffff;
        if rc == 258 { return false; }
        if rc != 0 { return true; }
        q.system_ref = 0;
        if (wosapi::call(wosapi::WINDOWS_GetAddrInfoExOverlappedResult,q.system_state)&0xffffffff) != 0 { return true; }
    }
    var next = system_lookup_word(q.system_state+32);
    var info: u8[72] = [0;72];
    while next != 0 && q.result.answers.len < 32 {
        let _ = wosapi::call(wosapi::WINDOWS_RtlMoveMemory,wosapi::address(info),next,72);
        next = binary::u64le(info,64) as! i64;
        let family = binary::u32le(info,4);
        let ptr = binary::u64le(info,32) as! i64;
        let length = if family == 2 { 16 } else if family == DESK_IPV6 { 28 } else { 0 };
        if ptr == 0 || length == 0 || binary::u64le(info,16) < (length as u64) { continue; }
        var copy: u8[28] = [0;28];
        let _ = wosapi::call(wosapi::WINDOWS_RtlMoveMemory,wosapi::address(copy),ptr,length);
        var ip = ResolvedAddress {};
        socket_from_host(ip.addr,copy);
        add_address(q.result,ip);
    }
    return true;
}
