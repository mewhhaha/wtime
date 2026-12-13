
// Private addition to process.goose for linking wtime-run only.
extern fn sys_pread(fd: i64, data: u8[:], offset: i64) -> i64;
extern fn sys_pwrite(fd: i64, data: const u8[:], offset: i64) -> i64;
extern fn sys_dup(fd: i64) -> i64;
extern fn sys_truncate(fd: i64, size: i64) -> i64;
extern fn sys_fdatasync(fd: i64) -> i64;
extern fn sys_utimensat(fd: i64, path: i64, times: u8[32]&, flags: i64) -> i64;
extern fn sys_readlinkat(fd: i64, path: u8[256]&, data: u8[:]) -> i64;

export fn wt_preopen(ptr: i64, len: i64) -> i64 {
    return open_path(ptr, len, true, 0x90000, 0);
}

fn relative_name(ptr: i64, n: i64, path: u8[4096]&) -> i64 {
    if n <= 0 { return -2; }
    if n >= 4096 { return -36; }
    guest_copy(ptr, path[..n]);
    if path[0] == '/' { return -13; }
    var start: i64 = 0;
    for i in n+1 {
        if i < n && path[i] == 0 { return -22; }
        if i == n || path[i] == '/' {
            if i-start == 2 && path[start] == '.' && path[start+1] == '.' { return -13; }
            start = i+1;
        }
    }
    path[n] = 0;
    return 0;
}

fn beneath(fd: i64, path: u8[4096]&, flags: i64) -> i64 {
    // RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS. Only creation takes a mode.
    var how: i64[3] = [flags | 0x80000, if (flags & 64) != 0 { 438 } else { 0 }, 10];
    for _ in 8 {
        let rc = sys_openat2(fd, path, how, 24);
        if rc != -11 { return rc; }
    }
    return -11;
}

export fn wt_open(ptr: i64, len: i64, fd: i64, flags: i64) -> i64 {
    var path: u8[4096] = [0; 4096];
    let rc = relative_name(ptr, len, path);
    if rc < 0 { return rc; }
    return beneath(fd, path, flags);
}

// Resolve parent directories first, then operate on the final entry
// without following it. This also applies to both sides of rename.
fn pin_parent(fd: i64, ptr: i64, len: i64, name: u8[256]&) -> i64 {
    var path: u8[4096] = [0; 4096];
    let rc = relative_name(ptr, len, path);
    if rc < 0 { return rc; }
    var start = len;
    while start > 0 && path[start-1] != '/' { start -= 1; }
    if start == len || (len-start == 1 && path[start] == '.') { return -22; }
    if len-start > 255 { return -36; }
    for i in len-start { name[i] = path[start+i]; }
    if start == 0 { return sys_dup(fd); }
    path[start-1] = 0;
    return beneath(fd, path, 0x210000);
}

export fn wt_mutate(ptr: i64, len: i64, target: i64, size: i64, fd: i64, other: i64, op: i64) -> i64 {
    var name: u8[256] = [0; 256];
    let dir = pin_parent(fd, ptr, len, name);
    if dir < 0 { return dir; }
    var rc: i64 = -22;
    if op == 0 { rc = sys_mkdirat(dir, name, 511); }
    if op == 1 || op == 2 { rc = sys_unlinkat(dir, name, if op == 1 { 512 } else { 0 }); }
    if op == 3 {
        var to: u8[256] = [0; 256];
        let dest = pin_parent(other, target, size, to);
        if dest < 0 { rc = dest; }
        else { rc = sys_renameat(dir, name, dest, to); let _ = sys_close(dest); }
    }
    let _ = sys_close(dir);
    return rc;
}

export fn wt_ctl(fd: i64, op: i64, arg: i64) -> i64 {
    if op == 0 { return sys_close(fd); }
    if op == 1 { return sys_dup(fd); }
    if op == 2 { return sys_truncate(fd, arg); }
    if op == 3 { return sys_fsync(fd); }
    if op == 4 { return sys_fdatasync(fd); }
    if op == 5 {
        // Reopen the already pinned file with independent O_APPEND status.
        var path: u8[256] = [0; 256];
        let prefix = "/proc/self/fd/";
        for i in prefix.len { path[i] = prefix[i]; }
        var n = prefix.len;
        var v = fd;
        while v >= 10 { n += 1; v /= 10; }
        v = fd;
        while n >= prefix.len { path[n] = (48+v%10) as u8; n -= 1; v /= 10; }
        return sys_openat(-100, path, 0x80401, 0);
    }
    return -22;
}

export fn wt_read(dst: i64, size: i64, fd: i64, offset: i64, op: i64) -> i64 {
    var buf: u8[4096] = [0; 4096];
    let count = if size < 4096 { size } else { 4096 };
    var rc: i64 = -22;
    if op == 0 { rc = sys_pread(fd, buf[..count], offset); }
    if op == 1 { rc = sys_getdents(fd, buf[..count]); }
    if op == 2 {
        var name: u8[256] = [0; 256];
        rc = sys_readlinkat(fd, name, buf[..count]);
    }
    if op == 3 && size >= 144 {
        var stat: i64[18] = [0; 18];
        rc = sys_fstat(fd, stat);
        if rc < 0 { return rc; }
        for i in 18 {
            for j in 8 { buf[8*i+j] = (stat[i] >> (8*j)) as! u8; }
        }
        rc = 144;
    }
    if rc > 0 { guest_store(dst, buf[..rc]); }
    return rc;
}

export fn wt_write(src: i64, size: i64, fd: i64, offset: i64, op: i64) -> i64 {
    if op == 2 && size == 32 {
        var times: u8[32] = [0; 32];
        guest_copy(src, times);
        return sys_utimensat(fd, 0, times, 0);
    }
    var buf: u8[4096] = [0; 4096];
    let n = if size < 4096 { size } else { 4096 };
    guest_copy(src, buf[..n]);
    if op == 1 { return sys_write(fd, buf[..n]); }
    return sys_pwrite(fd, buf[..n], offset);
}
