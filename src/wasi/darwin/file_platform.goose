namespace wwasi;

import std;
import os;
import binary;
import platform.call;
import platform.files;
import platform.metadata;

// libSystem reports -1 and sets errno. The private linker snapshots it
// before returning to Goose. Keep one errno domain for the WASI hosts.
fn darwin(rc: i64) -> i64 {
    if rc >= 0 { return rc; }
    let n = -1000-rc;
    if n == 1 { return -13; }
    if n == 35 { return -11; }
    if n == 45 || n == 102 { return -95; }
    if n == 62 { return -40; }
    if n == 63 { return -36; }
    if n == 66 { return -39; }
    if n == 78 { return -38; }
    if n == 84 { return -75; }
    if n >= 2 && n <= 34 { return -n; }
    return -5;
}

fn platform_name(part: const u8[:]) -> i64 {
    if part.len == 0 { return -2; }
    for ch in part { if ch == 0 || ch == '/' { return -22; } }
    return 0;
}

fn native_preopen(path: const u8[:]) -> i64 {
    for ch in path { if ch == 0 { return -22; } }
    var name: u8[>..] = [];
    name.append(path);
    name.push(0);
    // AT_FDCWD, O_DIRECTORY | O_CLOEXEC. The preopen is a host path.
    return darwin(wosapi::call(wosapi::DARWIN_openat,-2,wosapi::address(name),0x1100000));
}

fn platform_link(base: i64, leaf: const u8[:], fd: i64, buf: u8[:]) -> i64 {
    let _ = fd;
    var name: u8[>..] = [];
    name.append(leaf);
    name.push(0);
    return darwin(wosapi::call(wosapi::DARWIN_readlinkat,base,wosapi::address(name),wosapi::address(buf),buf.len));
}

fn platform_open(dir: i64, part: const u8[:], flags: i64, target: u8[>..]&) -> i64 {
    var name: u8[>..] = [];
    name.append(part);
    name.push(0);
    let nofollow = (flags&0x20000) != 0;
    let metadata = (flags&0x200000) != 0;
    var mode: i64 = 0x1000004 | (flags&3); // O_CLOEXEC | O_NONBLOCK
    if nofollow && metadata { mode |= 0x200000; } // O_SYMLINK
    else { mode |= 0x100; } // O_NOFOLLOW
    if (flags&64) != 0 { mode |= 0x200; }
    if (flags&128) != 0 { mode |= 0x800; }
    if (flags&512) != 0 { mode |= 0x400; }
    if (flags&65536) != 0 { mode |= 0x100000; }
    let rc = darwin(wosapi::call(wosapi::DARWIN_openat,dir,wosapi::address(name),mode,438));
    if (rc == -40 || rc == -20) && !nofollow {
        var buf: u8[4097] = [0;4097];
        let n = platform_link(dir,part,-1,buf);
        if n >= buf.len { return -36; }
        if n > 0 {
            target.append(buf[..n]);
            return -40;
        }
    }
    return rc;
}

fn platform_mutate(source: i64, leaf: const u8[:], dest: i64, name: const u8[:], op: i64) -> i64 {
    var old: u8[>..] = [];
    var fresh: u8[>..] = [];
    old.append(leaf);
    old.push(0);
    fresh.append(name);
    fresh.push(0);
    let p = wosapi::address(old);
    let q = wosapi::address(fresh);
    if op == 0 { return darwin(wosapi::call(wosapi::DARWIN_mkdirat,source,p,511)); }
    if op == 1 || op == 2 { return darwin(wosapi::call(wosapi::DARWIN_unlinkat,source,p,if op == 1 { 128 } else { 0 })); }
    if op == 3 { return darwin(wosapi::call(wosapi::DARWIN_renameat,source,p,dest,q)); }
    if op == 4 {
        // Never allow the OS to follow an unverified source link.
        return darwin(wosapi::call(wosapi::DARWIN_linkat,source,p,dest,q,0));
    }
    if op == 6 {
        if leaf.len == 0 || leaf[0] == '/' || leaf[0] == 92 { return -1; }
        for ch in leaf { if ch == 0 { return -22; } }
        return darwin(wosapi::call(wosapi::DARWIN_symlinkat,p,dest,q));
    }
    return -22;
}

fn native_ctl(fd: i64, op: i64, arg: i64) -> i64 {
    if op == 0 { return darwin(wosapi::call(wosapi::DARWIN_close,fd)); }
    if op == 1 || op == 5 { return darwin(wosapi::call(wosapi::DARWIN_dup,fd)); }
    if op == 2 { return darwin(wosapi::call(wosapi::DARWIN_ftruncate,fd,arg)); }
    if op == 3 || op == 4 { return darwin(wosapi::call(wosapi::DARWIN_fsync,fd)); }
    if op == 6 || op == 7 { return darwin(wosapi::call(wosapi::DARWIN_lseek,fd,arg,if op == 6 { 1 } else { 0 })); }
    return -22;
}

fn darwin_stat(buf: u8[:], fd: i64) -> i64 {
    if buf.len < 144 { return -22; }
    var data: u8[144] = [0;144];
    let rc = darwin(wosapi::call(wosapi::DARWIN_fstat,fd,wosapi::address(data)));
    if rc < 0 { return rc; }
    for i in 144 { buf[i] = 0; }
    file_word(buf,0,binary::u32le(data,0));
    file_word(buf,8,binary::u64le(data,8));
    file_word(buf,16,binary::u16le(data,6));
    file_word(buf,24,binary::u16le(data,4));
    file_word(buf,48,binary::u64le(data,96));
    buf[72..120].move_from(data[32..80]);
    return 144;
}

fn darwin_dir(buf: u8[:], fd: i64) -> i64 {
    // Each Darwin dirent has a longer header than the packed record.
    // Converting an entire block avoids dropping names on a short read.
    var data: u8[4096] = [0;4096];
    var base: u8[8] = [0;8];
    let n = darwin(wosapi::call(wosapi::DARWIN_getdirentries64,fd,wosapi::address(data),
        if buf.len < data.len { buf.len } else { data.len },wosapi::address(base)));
    if n <= 0 { return n; }
    var pos: i64 = 0;
    var written: i64 = 0;
    while pos < n {
        if n-pos < 22 { return -5; }
        let size = binary::u16le(data,pos+16) as i64;
        let length = binary::u16le(data,pos+18) as i64;
        if size < 22+length || size > n-pos { return -5; }
        let used = file_record(buf[written..],binary::u64le(data,pos),binary::u64le(data,pos+8),
            data[pos+20],data[pos+21..pos+21+length]);
        if used < 0 { return used; }
        written += used;
        pos += size;
    }
    return written;
}

fn native_read(buf: u8[:], fd: i64, offset: i64, op: i64) -> i64 {
    if op == 3 { return darwin_stat(buf,fd); }
    if op == 1 { return darwin_dir(buf,fd); }
    if op != 0 || offset < 0 { return -22; }
    return darwin(wosapi::call(wosapi::DARWIN_pread,fd,wosapi::address(buf),buf.len,offset));
}

fn native_write(buf: const u8[:], fd: i64, offset: i64, op: i64) -> i64 {
    if op == 2 {
        if buf.len != 32 { return -22; }
        var times: u8[32] = [0;32];
        times[..].move_from(buf);
        for i in 2 {
            let at = 16*i+8;
            let ns = binary::u64le(buf,at);
            if ns == 1073741822 { file_word(times,at,0xfffffffffffffffe); }
            else if ns == 1073741823 { file_word(times,at,0xffffffffffffffff); }
        }
        return darwin(wosapi::call(wosapi::DARWIN_futimens,fd,wosapi::address(times)));
    }
    if op == 1 {
        // dup shares its file status flags. Restore them before returning
        // to the guest so the next pwrite keeps its requested position.
        let old = darwin(wosapi::call(wosapi::DARWIN_fcntl,fd,3));
        if old < 0 { return old; }
        let set = darwin(wosapi::call(wosapi::DARWIN_fcntl,fd,4,old|8));
        if set < 0 { return set; }
        let rc = darwin(wosapi::call(wosapi::DARWIN_write,fd,wosapi::address(buf),buf.len));
        let restore = darwin(wosapi::call(wosapi::DARWIN_fcntl,fd,4,old));
        return if restore < 0 { restore } else { rc };
    }
    if op != 0 || offset < 0 { return -22; }
    return darwin(wosapi::call(wosapi::DARWIN_pwrite,fd,wosapi::address(buf),buf.len,offset));
}

let HOST_SEPARATOR: u8 = '/';

fn tool_file_error(path: const u8[:]) -> i64 {
    return if is_dir(path) { 21 } else { 2 };
}

fn tool_finish(fd: i64, executable: bool) -> bool {
    let mode: i64 = if executable { 493 } else { 384 };
    return wosapi::call(wosapi::DARWIN_fchmod,fd,mode) == 0;
}

fn tool_dirname(fd: i64, out: u8[>..]&) -> bool {
    var buf: u8[1024] = [0;1024];
    // F_GETPATH includes the resolved parent directory.
    if wosapi::call(wosapi::DARWIN_fcntl,fd,50,wosapi::address(buf)) != 0 { return false; }
    for b in buf {
        if b == 0 { return out.len > 0; }
        out.push(b);
    }
    return false;
}

fn tool_pid() -> i64 {
    return wosapi::call(wosapi::DARWIN_getpid)&0xffffffff;
}

fn tool_os_error(rc: i64) -> i64 {
    if rc == -36 { return 63; }
    if rc == -39 { return 66; }
    if rc == -40 { return 62; }
    return -rc;
}

fn tool_open_input(path: const u8[:]) -> i64 {
    var name: u8[>..] = [];
    name.append(path);
    name.push(0);
    // Do not block opening a FIFO before checking the descriptor type.
    // AT_FDCWD, O_CLOEXEC | O_NOCTTY | O_NONBLOCK.
    return wosapi::call(wosapi::DARWIN_openat,-2,wosapi::address(name),0x1020004);
}
