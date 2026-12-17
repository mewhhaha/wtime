namespace wwasi;

import std;
import os;
import binary;
import platform.call;
import platform.files;
import wasi.command_platform;
import wasi.tool_files;

fn cache_status(fd: i64, dir: bool) -> i64 {
    var data: u8[144] = [0;144];
    let rc = darwin(wosapi::call(wosapi::DARWIN_fstat,fd,wosapi::address(data)));
    if rc < 0 { return rc; }
    let mode = binary::u16le(data,4);
    if (mode&0xf000) != (if dir { 0x4000 } else { 0x8000 }) { return -20; }
    let uid = wosapi::call(wosapi::DARWIN_geteuid)&0xffffffff;
    if binary::u32le(data,16) != uid { return -13; }
    if dir && (mode&511) != 448 { return darwin(wosapi::call(wosapi::DARWIN_fchmod,fd,448)); }
    if !dir && (mode&18) != 0 { return -13; }
    return 0;
}

fn cache_directory(parent: i64, part: const u8[:], last: bool) -> i64 {
    var name: u8[>..] = [];
    name.append(part);
    name.push(0);
    let at = wosapi::address(name);
    // The Rust command permits a system alias such as /tmp in a parent,
    // but opens the terminal directory without following a symbolic link.
    let flags: i64 = if last { 0x1100100 } else { 0x1100000 };
    var fd = darwin(wosapi::call(wosapi::DARWIN_openat,parent,at,flags));
    if fd == -2 {
        let mk = darwin(wosapi::call(wosapi::DARWIN_mkdirat,parent,at,448));
        if mk < 0 && mk != -17 { return mk; }
        fd = darwin(wosapi::call(wosapi::DARWIN_openat,parent,at,flags));
    }
    if fd == -20 && last {
        var link: u8[1] = [0];
        if platform_link(parent,part,-1,link) > 0 { return -40; }
    }
    return fd;
}

fn native_cache_dir(path: const u8[:], embedding: i64) -> i64 {
    let _ = embedding;
    if path.len == 0 { return -22; }
    for b in path { if b == 0 { return -22; } }
    var end = path.len;
    while end > 0 {
        if path[end-1] == '/' { end -= 1; }
        else if end >= 2 && path[end-2..end] == "/." { end -= 2; }
        else { break; }
    }
    if end == 0 { return -22; }
    var dir: i64 = -2; // AT_FDCWD
    if path[0] == '/' {
        dir = native_preopen("/");
        if dir < 0 { return dir; }
    }
    var pos: i64 = 0;
    while pos < end {
        while pos < end && path[pos] == '/' { pos += 1; }
        let start = pos;
        while pos < end && path[pos] != '/' { pos += 1; }
        let next = cache_directory(dir,path[start..pos],pos == end);
        if dir >= 0 { let _ = native_ctl(dir,0,0); }
        if next < 0 { return next; }
        dir = next;
    }
    let status = cache_status(dir,true);
    if status < 0 { let _ = native_ctl(dir,0,0); return status; }
    return dir;
}

fn native_cache_entry(dir: i64, name: const u8[:], data: const u8[:]) -> i64 {
    if name.len != 64 || platform_name(name) != 0 { return -22; }
    var leaf: u8[>..] = [];
    format(leaf,name,".wtaot");
    if data.len == 0 {
        leaf.push(0);
        // O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK, including on named pipes.
        let file = darwin(wosapi::call(wosapi::DARWIN_openat,dir,wosapi::address(leaf),0x1000104));
        if file < 0 { return file; }
        let status = cache_status(file,false);
        if status < 0 { let _ = native_ctl(file,0,0); return status; }
        return file;
    }
    var tmp: u8[>..] = [];
    format(tmp,".tmp-",tool_pid(),"-",clock_ns(),".wtaot");
    let file = cache_temp(dir,tmp);
    if file < 0 { return file; }
    var status = wpath::write_buffer(file,data);
    if status == 0 { status = darwin(wosapi::call(wosapi::DARWIN_fchmod,file,292)); } // 0444
    let closed = native_ctl(file,0,0);
    if status == 0 { status = closed; }
    if status == 0 { status = platform_mutate(dir,tmp,dir,leaf,3); }
    if status != 0 { let _ = platform_mutate(dir,tmp,dir,[],2); }
    return status;
}

fn cache_temp(dir: i64, tmp: const u8[:]) -> i64 {
    var name: u8[>..] = [];
    name.append(tmp);
    name.push(0);
    // O_CLOEXEC | O_NOFOLLOW | O_EXCL | O_CREAT | O_WRONLY, mode 0600.
    return darwin(wosapi::call(wosapi::DARWIN_openat,dir,wosapi::address(name),0x1000b01,384));
}
