namespace wpath;

import std;
import os;
import binary;
import wasi.command_platform;
import wasi.cli_error;

let SEPARATOR: u8 = wwasi::HOST_SEPARATOR;

// Read every native block before sorting. A NUL terminator also preserves
// filenames containing line breaks on Darwin.
fn list_names(path: const u8[:], out: u8[>..]&) -> bool {
    let fd = wwasi::native_preopen(path);
    if fd < 0 { return false; }
    var buf: u8[4096] = [0;4096];
    var ok = true;
    while true {
        let n = wwasi::native_read(buf,fd,0,1);
        if n == 0 { break; }
        if n < 0 || n > buf.len { ok = false; break; }
        var pos: i64 = 0;
        while pos < n {
            if n-pos < 20 { ok = false; break; }
            let size = binary::u16le(buf,pos+16) as i64;
            if size < 20 || size > n-pos { ok = false; break; }
            let name = buf[pos+19..pos+size-1];
            if name != "." && name != ".." {
                out.append(name);
                out.push(0);
            }
            pos += size;
        }
        if !ok { break; }
    }
    let _ = wwasi::native_ctl(fd,0,0);
    return ok;
}

fn file_error(path: const u8[:], out: u8[>..]&) {
    let code = wwasi::tool_file_error(path);
    wwasi::cli_os_error(out,-1000-code);
}

let DESKTOP = true;
let NATIVE_HOST = false;

fn host_cpu_mask() -> i64 { return -1; }
fn host_sha256_blocks(state: u8[:], src: const u8[:]) -> bool { let _ = state; let _ = src; return false; }

fn write_buffer(fd: i64, data: const u8[:]) -> i64 {
    var pos: i64 = 0;
    while pos < data.len {
        let end = if data.len-pos > 67108864 { pos+67108864 } else { data.len };
        let n = wwasi::native_write(data[pos..end],fd,pos,0);
        if n <= 0 || n > end-pos { return if n < 0 { n } else { -5 }; }
        pos += n;
    }
    return 0;
}

// Keep both names relative to the same parent handle. The temporary
// file is created exclusively and the destination only changes at rename.
fn write_leaf(dir: i64, leaf: const u8[:], tmp: const u8[:], data: const u8[:], executable: bool) -> i64, bool {
    if wwasi::platform_name(leaf) < 0 || leaf == "." || leaf == ".." || leaf == tmp { return -22, true; }
    let fd = wwasi::native_open(tmp,dir,0x200c1);
    if fd < 0 { return fd, false; }
    var rc = write_buffer(fd,data);
    if rc == 0 && !wwasi::tool_finish(fd,executable) { rc = -13; }
    let closed = wwasi::native_ctl(fd,0,0);
    if rc == 0 { rc = closed; }
    let rename = rc == 0;
    if rename { rc = wwasi::platform_mutate(dir,tmp,dir,leaf,3); }
    if rc != 0 { let _ = wwasi::platform_mutate(dir,tmp,dir,[],2); }
    return rc, rename;
}

fn write_output(path: const u8[:], data: const u8[:], msg: u8[>..]&, executable: bool = true, direct: bool = true) -> bool {
    var start = path.len;
    while start > 0 && path[start-1] != '/' && path[start-1] != SEPARATOR { start -= 1; }
    if start == path.len { return false; }
    let leaf = path[start..];
    let parent = if start > 0 { path[..start] } else { "." };
    var tmp: u8[>..] = [];
    if direct {
        // One direct artifact per invocation, as in the original CLI.
        format(tmp,".",leaf,".",wwasi::tool_pid(),".0.tmp");
    } else {
        var nonce: u8[16] = [0;16];
        if !random_bytes(nonce) { return false; }
        tmp.append(".wtime-");
        let digits = "0123456789abcdef";
        for b in nonce {
            tmp.push(digits[b>>4]);
            tmp.push(digits[b&15]);
        }
    }
    let dir = wwasi::native_preopen(parent);
    var rc = dir;
    var dest = false;
    if dir >= 0 {
        let error, renamed = write_leaf(dir,leaf,tmp,data,executable);
        let _ = wwasi::native_ctl(dir,0,0);
        if error == 0 { return true; }
        rc = error;
        dest = renamed;
    }
    if direct {
        if dest { msg.append(path); }
        else {
            if start > 1 { msg.append(path[..start-1]); }
            else if start == 0 { msg.push('.'); }
            msg.push(SEPARATOR);
            msg.append(tmp);
        }
        msg.append(": ");
        wwasi::cli_os_error(msg,-1000-wwasi::tool_os_error(rc));
    }
    return false;
}

fn replace_file(path: const u8[:], data: const u8[:], executable: bool = false) -> bool {
    var unused: u8[>..] = [];
    return write_output(path,data,unused,executable,false);
}

fn canonical_directory(path: const u8[:], out: u8[>..]&) -> bool {
    let dir = wwasi::native_preopen(path);
    if dir < 0 { return false; }
    let ok = wwasi::tool_dirname(dir,out);
    let _ = wwasi::native_ctl(dir,0,0);
    return ok;
}

// Check the already open file, then enforce the limit even if it grows
// while being read. The extra byte distinguishes an exact fit from overflow.
fn read_input(fd: i64, limit: u64, out: u8[>..]&, size: u64&) -> i64 {
    var stat: u8[144] = [0;144];
    let rc = wwasi::native_read(stat,fd,0,3);
    if rc < 0 { return -1000-wwasi::tool_os_error(rc); }
    if (binary::u32le(stat,24)&0xf000) != 0x8000 { return -1; }
    size = binary::u64le(stat,48);
    if size > limit { return -27; }
    var buf: u8[>..] = [];
    buf.resize(if size < 1048576 { (size as i64)+1 } else { 1048576 },0);
    loop {
        let remaining = (limit as i64)-out.len+1;
        let n = wwasi::native_read(buf[..if remaining < buf.len { remaining } else { buf.len }],fd,out.len,0);
        if n == 0 { return 0; }
        if n == -4 { continue; }
        if n < 0 { return -1000-wwasi::tool_os_error(n); }
        if n >= remaining { return -27; }
        out.append(buf[..n]);
        if n == buf.len && n < 1048576 { buf.resize(1048576,0); }
    }
}

fn read_regular(path: const u8[:], limit: u64, out: u8[>..]&, size: u64&) -> i64 {
    let fd = wwasi::tool_open_input(path);
    if fd < 0 { return fd; }
    let rc = read_input(fd,limit,out,size);
    let _ = wwasi::native_ctl(fd,0,0);
    return rc;
}

fn ensure_cache_dir(path: const u8[:], resolved: u8[>..]&, msg: u8[>..]&) -> bool {
    let _ = path; let _ = resolved; let _ = msg;
    return false;
}

fn read_cache_entry(dir: const u8[:], key: const u8[:], name: const u8[:],
                    sha: u8[>..]&, art: u8[>..]&) -> i64 {
    let _ = dir; let _ = key; let _ = name; let _ = sha; let _ = art;
    return 0;
}

fn cache_entry_leaves(dir: const u8[:], key: const u8[:], name: const u8[:], slot: i64, lanes: i64, out: u8[>..]&) -> i64 {
    let _ = dir; let _ = key; let _ = name; let _ = slot; let _ = lanes; let _ = out;
    return -1;
}

fn publish_cache_entry(dir: const u8[:], key: const u8[:], name: const u8[:],
                       art: const u8[:], sha: const u8[:], msg: u8[>..]&) -> bool {
    let _ = dir; let _ = key; let _ = name; let _ = art; let _ = sha; let _ = msg;
    return false;
}
