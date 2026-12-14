namespace wcapi;

import std;
import decode.reader;
import c_api.native;

let VERSION = "0.15.0\x00";
let EMPTY = "\x00";
let OOM = "failed to allocate error\x00";

export fn wtime_version() -> u64 { return address(VERSION); }

fn owned_string(bytes: const u8[:]) -> u64 {
    let ptr = alloc((bytes.len as u64)+1);
    // Native allocations are zero-filled, including the terminator.
    if ptr != 0 && bytes.len != 0 { copy_out(ptr,bytes); }
    return ptr;
}

fn error(message: const u8[:]) -> u64 {
    var text: u8[>..] = [];
    for c in message {
        if c == 0 { text.append("\\0"); }
        else { text.push(c); }
    }
    let handle = owned_string(text);
    return if handle == 0 { address(OOM) } else { handle };
}

fn fail(out: u64, message: const u8[:]) -> u64 {
    if out != 0 { save(out,error(message)); }
    return 0;
}

fn read_string(ptr: u64, name: const u8[:], out: u8[>..]&) -> u64 {
    if ptr == 0 { return error(str("null pointer passed for '",name,"'")); }
    out.resize(strlen(ptr) as i64,0);
    copy_in(ptr,out);
    if !wdec::is_valid_utf8(out) { return error(str("invalid UTF-8 string passed for '",name,"'")); }
    return 0;
}

// Match CStr::to_string_lossy, replacing one maximal invalid subsequence
// at a time. A non-continuation starts the next character.
fn lossy(bytes: const u8[:], out: u8[>..]&) {
    var i: i64 = 0;
    while i < bytes.len {
        let start = i;
        let c = bytes[i];
        i += 1;
        if c < 128 { out.push(c); continue; }
        var n: i64 = 0;
        if c >= 0xc2 && c <= 0xdf { n = 1; }
        if c >= 0xe0 && c <= 0xef { n = 2; }
        if c >= 0xf0 && c <= 0xf4 { n = 3; }
        while i <= start+n && i < bytes.len {
            let b = bytes[i];
            if b < 0x80 || b > 0xbf { break; }
            if i == start+1 && ((c == 0xe0 && b < 0xa0) || (c == 0xed && b > 0x9f)
                || (c == 0xf0 && b < 0x90) || (c == 0xf4 && b > 0x8f)) { break; }
            i += 1;
        }
        if n != 0 && i == start+n+1 { out.append(bytes[start..i]); }
        else { out.append("\xef\xbf\xbd"); }
    }
}

export fn wtime_error_new(message: u64) -> u64 {
    if message == 0 { return error("host error"); }
    var raw: u8[>..] = [];
    raw.resize(strlen(message) as i64,0);
    copy_in(message,raw);
    var text: u8[>..] = [];
    lossy(raw,text);
    return error(text);
}

export fn wtime_error_message(err: u64) -> u64 {
    return if err == 0 { address(EMPTY) } else { err };
}

export fn wtime_error_delete(err: u64) {
    if err != address(OOM) { release(err); }
}

export fn wtime_bytes_delete(bytes: u64) {
    if bytes == 0 { return; }
    if load(bytes+8) != 0 { release(load(bytes)); }
    save(bytes,0);
    save(bytes+8,0);
}

export fn wtime_wasi_result_delete(result: u64) {
    if result == 0 { return; }
    wtime_bytes_delete(result+8);
    wtime_bytes_delete(result+24);
}
