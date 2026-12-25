
// Private addition to process.goose for linking trusted Linux hosts only.
extern fn sys_pread(fd: i64, data: u8[:], offset: i64) -> i64;
extern fn sys_pwrite(fd: i64, data: const u8[:], offset: i64) -> i64;
extern fn write_buffer(fd: i64, buf: i64, size: i64) -> i64;
extern fn pread_buffer(fd: i64, buf: i64, size: i64, offset: i64) -> i64;
extern fn sys_dup(fd: i64) -> i64;
extern fn sys_lseek(fd: i64, off: i64, whence: i64) -> i64;
extern fn sys_truncate(fd: i64, size: i64) -> i64;
extern fn sys_fdatasync(fd: i64) -> i64;
extern fn sys_utimensat(fd: i64, path: u8[1]&, times: u8[32]&, flags: i64) -> i64;
extern fn sys_linkat(fd: i64, old: u8[256]&, dest: i64, name: u8[256]&, flags: i64) -> i64;
extern fn sys_symlinkat(target: u8[4096]&, dest: i64, name: u8[256]&) -> i64;
extern fn sys_readlinkat(fd: i64, path: u8[256]&, data: u8[:]) -> i64;

export fn wt_preopen(ptr: i64, len: i64) -> i64 {
    if len == 0 { return -2; }
    return cli_open(ptr, len, 0x90000); // O_RDONLY | O_DIRECTORY | O_CLOEXEC
}

fn relative_name(ptr: i64, n: i64, path: u8[4096]&) -> i64 {
    if n <= 0 { return -2; }
    if n >= 4096 { return -36; }
    guest_copy(ptr, path[..n]);
    if path[0] == '/' || path[0] == 92 { return -1; }
    // Let RESOLVE_BENEATH check internal ".." against the real directory
    // stack, including symlinks. A leading ".." always escapes.
    var first = true;
    var start: i64 = 0;
    for i in n+1 {
        if i < n && path[i] == 0 { return -22; }
        if i == n || path[i] == '/' {
            if first && i-start == 2 && path[start] == '.' && path[start+1] == '.' { return -1; }
            if i-start > 1 || (i > start && path[start] != '.') { first = false; }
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
        // EXDEV from a RESOLVE_BENEATH lookup denotes a path outside the grant.
        if rc == -18 { return -1; }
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
    // Resolve the parent of a trailing dot before applying the operation
    // to that directory. Missing and non-directory parents fail here.
    if start == len { return -22; }
    if len-start == 2 && path[start] == '.' && path[start+1] == '.' { return -1; }
    if len-start > 255 { return -36; }
    for i in len-start { name[i] = path[start+i]; }
    if start == 0 { return sys_dup(fd); }
    path[start-1] = 0;
    return beneath(fd, path, 0x210000);
}

fn proc_path(fd: i64, path: u8[256]&) {
    let prefix = "/proc/self/fd/";
    for i in prefix.len { path[i] = prefix[i]; }
    var n = prefix.len;
    var v = fd;
    while v >= 10 { n += 1; v /= 10; }
    v = fd;
    while n >= prefix.len { path[n] = (48+v%10) as u8; n -= 1; v /= 10; }
}

fn create_link(ptr: i64, len: i64, fd: i64, dest: i64, to: u8[256]&, op: i64) -> i64 {
    if op == 6 {
        // A symlink stores its target literally. Resolution on use still
        // goes through the same confined open as any other guest path.
        if len <= 0 { return -1; }
        if len >= 4096 { return -36; }
        var target: u8[4096] = [0; 4096];
        guest_copy(ptr, target[..len]);
        if target[0] == '/' || target[0] == 92 { return -1; }
        for i in len { if target[i] == 0 { return -22; } }
        return sys_symlinkat(target, dest, to);
    }
    var name: u8[256] = [0; 256];
    if op == 5 {
        // Pin the followed source before linking. AT_SYMLINK_FOLLOW applies
        // only to our own procfs reference, never to a user-supplied path.
        let source = wt_open(ptr, len, fd, 0x200000);
        if source < 0 { return source; }
        proc_path(source, name);
        let rc = sys_linkat(-100, name, dest, to, 1024);
        let _ = sys_close(source);
        return rc;
    }
    let dir = pin_parent(fd, ptr, len, name);
    if dir < 0 { return dir; }
    let rc = sys_linkat(dir, name, dest, to, 0);
    let _ = sys_close(dir);
    return rc;
}

export fn wt_mutate(ptr: i64, len: i64, target: i64, size: i64, fd: i64, other: i64, op: i64) -> i64 {
    if op >= 4 && op <= 6 {
        var to: u8[256] = [0; 256];
        let dest = pin_parent(other, target, size, to);
        if dest < 0 { return dest; }
        let rc = create_link(ptr, len, fd, dest, to, op);
        let _ = sys_close(dest);
        return rc;
    }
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
    if op == 6 { return sys_lseek(fd, 0, 1); }
    if op == 7 { return sys_lseek(fd, arg, 0); }
    if op == 2 { return sys_truncate(fd, arg); }
    if op == 3 { return sys_fsync(fd); }
    if op == 4 { return sys_fdatasync(fd); }
    if op == 5 {
        // Reopen the already pinned file with independent O_APPEND status.
        var path: u8[256] = [0; 256];
        proc_path(fd, path);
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
        // AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW operates on the pinned inode,
        // including an O_PATH descriptor for a symlink or directory.
        var empty: u8[1] = [0];
        return sys_utimensat(fd, empty, times, 0x1100);
    }
    var buf: u8[4096] = [0; 4096];
    let n = if size < 4096 { size } else { 4096 };
    guest_copy(src, buf[..n]);
    if op == 1 { return sys_write(fd, buf[..n]); }
    return sys_pwrite(fd, buf[..n], offset);
}

// Nonblocking IPv4/IPv6 operations for the trusted host only. Address
// structures stay in the helper. Payloads use the runner's checked range.
extern fn sys_socket(family: i64, kind: i64, proto: i64) -> i64;
extern fn sys_bind(fd: i64, addr: u8[28]&, size: i64) -> i64;
extern fn sys_connect(fd: i64, addr: u8[28]&, size: i64) -> i64;
extern fn sys_resolve_connect(fd: i64, addr: u8[110]&, size: i64) -> i64;
extern fn sys_listen(fd: i64, backlog: i64) -> i64;
extern fn sys_accept(fd: i64, addr: u8[28]&, size: u32[1]&, flags: i64) -> i64;
extern fn sys_local(fd: i64, addr: u8[28]&, size: u32[1]&) -> i64;
extern fn sys_remote(fd: i64, addr: u8[28]&, size: u32[1]&) -> i64;
extern fn sys_shutdown(fd: i64, how: i64) -> i64;
extern fn sys_sock_error(fd: i64, level: i64, opt: i64, out: u32[1]&, size: u32[1]&) -> i64;
extern fn sys_set_option(fd: i64, level: i64, opt: i64, value: u32[1]&, size: i64) -> i64;
extern fn sys_fionread(fd: i64, request: i64, count: i32[1]&) -> i64;
extern fn sys_poll_many(fds: i64, count: i64, timeout: i64) -> i64;
extern fn sys_send_guest(fd: i64, ptr: i64, size: i64, flags: i64, addr: u8[28]&, len: i64) -> i64;
extern fn sys_recv_guest(fd: i64, ptr: i64, size: i64, flags: i64, addr: u8[28]&, len: u32[1]&) -> i64;

export fn wt_socket(op: i64, fd: i64, arg: i64, ptr: i64, size: i64) -> i64 {
    if op == 0 {
        if (fd != 2 && fd != 10) || (arg != 1 && arg != 2) { return -22; }
        return sys_socket(fd, arg | 0x80800, 0);
    }
    if op == 16 {
        // This is the host's fixed name service. No guest pathname or fd
        // is accepted here, and the handle stays private to the resolver.
        let endpoint = "\x01\x00/run/systemd/resolve/io.systemd.Resolve\x00";
        var address: u8[110] = [0;110];
        address[..endpoint.len].move_from(endpoint);
        let sock = sys_socket(1,0x80801,0);
        if sock < 0 { return sock; }
        let rc = sys_resolve_connect(sock,address,endpoint.len);
        if rc != 0 { let _ = sys_close(sock); return rc; }
        return sock;
    }
    if op == 3 { return sys_listen(fd, arg); }
    if op == 7 { return sys_shutdown(fd, arg); }
    if op == 8 {
        var err: u32[1] = [0];
        var len: u32[1] = [4];
        let rc = sys_sock_error(fd, 1, 4, err, len);
        return if rc < 0 { rc } else { 0-(err[0] as i64) };
    }
    if op == 9 {
        // A later pollfd can be the only ready descriptor. Wait on the
        // whole checked slice with one deadline, including infinite waits.
        if size < 0 || size%8 != 0 { return -22; }
        guest_check(ptr,size);
        return sys_poll_many(store_address(ptr),size/8,arg);
    }
    if op == 12 {
        var count: i32[1] = [0];
        let rc = sys_fionread(fd,0x541b,count);
        return if rc < 0 { rc } else { count[0] as i64 };
    }
    if op == 13 {
        var stat: i64[18] = [0;18];
        let rc = sys_fstat(fd,stat);
        if rc < 0 { return rc; }
        let kind = stat[3] & 0xf000;
        return if kind == 0x1000 || kind == 0xc000 { 1 } else { 0 };
    }
    if op == 14 || op == 15 {
        var ttl: u32[1] = [0];
        var len: u32[1] = [4];
        let rc = sys_sock_error(fd, if op == 14 { 0 } else { 41 }, if op == 14 { 2 } else { 16 }, ttl, len);
        return if rc < 0 { rc } else { ttl[0] as i64 };
    }
    if op == 10 || op == 11 {
        if arg < 1 || arg > 255 { return -22; }
        var ttl: u32[1] = [arg as u32];
        if op == 10 { return sys_set_option(fd, 0, 2, ttl, 4); } // IP_TTL
        return sys_set_option(fd, 41, 16, ttl, 4); // IPV6_UNICAST_HOPS
    }
    var addr: u8[28] = [0; 28];
    var len: u32[1] = [28];
    if size != 28 { return -22; }
    if op == 1 || op == 2 {
        guest_copy(ptr, addr);
        if op == 1 { return sys_bind(fd, addr, 28); }
        return sys_connect(fd, addr, 28);
    }
    var rc: i64 = -22;
    if op == 4 { rc = sys_accept(fd, addr, len, 0x80800); }
    if op == 5 { rc = sys_local(fd, addr, len); }
    if op == 6 { rc = sys_remote(fd, addr, len); }
    if rc >= 0 { guest_store(ptr, addr); }
    return rc;
}

export fn wt_send(fd: i64, ptr: i64, size: i64, dest: i64, len: i64) -> i64 {
    if len != 0 && len != 28 { return -22; }
    guest_check(ptr, size);
    var addr: u8[28] = [0; 28];
    if len != 0 { guest_copy(dest, addr); }
    return sys_send_guest(fd, ptr, size, 0x4000, addr, len); // MSG_NOSIGNAL
}

export fn wt_recv(fd: i64, ptr: i64, size: i64, src: i64, len: i64) -> i64 {
    if len != 0 && len != 28 { return -22; }
    guest_check(ptr, size);
    var addr: u8[28] = [0; 28];
    var n: u32[1] = [28];
    let rc = sys_recv_guest(fd, ptr, size, 0, addr, n);
    if rc >= 0 && len != 0 { guest_store(src, addr); }
    return rc;
}

// The trusted listener stays single-threaded. A request worker inherits
// the accepted socket and a private copy of the interpreter. A single
// seqpacket carries completion and any pipelined input back to the listener.
extern fn sys_socketpair(family: i64, kind: i64, protocol: i64, pair: u8[8]&) -> i64;
// Use fork semantics without delivering SIGCHLD to the embedding
// application or letting a host waitpid(-1) reap request workers.
extern fn sys_clone(flags: i64, stack: i64, parent_tid: i64, child_tid: i64, tls: i64) -> i64;
let WAIT_CLONE: i64 = 0x80000000;
// Trusted Linux x64 reactor. epoll_event is packed (4 flag bytes,
// 8 data bytes). Wait writes directly into the checked output range.
extern fn sys_epoll_create1(flags: i64) -> i64;
extern fn sys_epoll_ctl(ep: i64, op: i64, fd: i64, event: u8[12]&) -> i64;
extern fn sys_epoll_wait(ep: i64, events: i64, count: i64, timeout: i64) -> i64;
extern fn sys_fcntl(fd: i64, op: i64, arg: i64) -> i64;

export fn wt_reactor(op: i64, ep: i64, fd: i64, arg: i64, ptr: i64, size: i64) -> i64 {
    if op == 0 { return sys_epoll_create1(0x80000); }
    if op == 1 { return sys_eventfd2(0,0x80800); }
    if op == 2 { return sys_fcntl(fd,1030,0); } // F_DUPFD_CLOEXEC
    if op == 3 { return sys_fcntl(fd,1,0); } // F_GETFD
    if op == 4 {
        var event: u8[12] = [0;12];
        if arg < 1 || arg > 3 || size != 12 { return -22; }
        guest_copy(ptr,event);
        return sys_epoll_ctl(ep,arg,fd,event);
    }
    if op == 5 {
        if size < 12 || size > 4096*12 || size%12 != 0 { return -22; }
        guest_check(ptr,size);
        return sys_epoll_wait(ep,store_address(ptr),size/12,arg);
    }
    if op == 6 || op == 7 {
        var word: u8[8] = [1,0,0,0,0,0,0,0];
        loop {
            let rc = if op == 6 { sys_write(fd,word) } else { sys_read(fd,word) };
            if rc == -4 { continue; }
            if rc == 8 || rc == -11 { return 0; }
            return if rc < 0 { rc } else { -5 };
        }
    }
    return -22;
}

// A nonblocking semaphore is shared by every listener after fork.
// Reads claim exactly one request slot. Writes release it after reaping.
extern fn sys_eventfd2(count: i64, flags: i64) -> i64;
export fn wt_pool(fd: i64, op: i64) -> i64 {
    if fd == -1 { return sys_eventfd2(op,0x80801); }
    var token: u8[8] = [1,0,0,0,0,0,0,0];
    loop {
        let n = if op == 0 { sys_read(fd,token) } else { sys_write(fd,token) };
        if n == -4 { continue; }
        return if n == 8 { 0 } else if n < 0 { n } else { -5 };
    }
}

extern fn sys_affinity(pid: i64, size: i64, mask: u8[1024]&) -> i64;

export fn wt_parallelism() -> i64 {
    var mask: u8[1024] = [0;1024];
    let n = sys_affinity(0,1024,mask);
    if n <= 0 || n > 1024 { return 1; }
    var cpus: i64 = 0;
    for i in n {
        var b = mask[i];
        while b != 0 { b &= b-1; cpus += 1; }
    }
    return if cpus > 0 { cpus } else { 1 };
}

extern fn sys_getpid() -> i64;
extern fn sys_exit_group(code: i64) -> i64;
extern fn sys_getppid() -> i64;
extern fn sys_prctl(op: i64, arg: i64, a: i64, b: i64, c: i64) -> i64;
extern fn sys_wait4(pid: i64, status: i32[1]&, flags: i64, usage: i64) -> i64;

extern fn sys_sigprocmask(how: i64, mask: u64[1]&, old: u64[1]&, size: i64) -> i64;
extern fn sys_signalfd(fd: i64, mask: u64[1]&, size: i64, flags: i64) -> i64;
extern fn sys_kill(pid: i64, signo: i64) -> i64;

// The serve command owns its process and exits after teardown.
export fn wt_shutdown_fd() -> i64 {
    var mask: u64[1] = [0x4002]; // SIGINT and SIGTERM
    var old: u64[1] = [0];
    let fd = sys_signalfd(-1,mask,8,0x80800);
    if fd < 0 { return fd; }
    let rc = sys_sigprocmask(0,mask,old,8);
    if rc < 0 { let _ = sys_close(fd); return rc; }
    return fd;
}

extern fn signal_address(which: i64) -> i64;
extern fn sys_sigaction(sig: i64, action: i64[4]&, old: i64[4]&, size: i64) -> i64;
extern fn sys_getaction(sig: i64, zero: i64, old: i64[4]&, size: i64) -> i64;

// Process state outside all guest memories. Words 0..3 hold fd+1,
// in-flight handlers, the eventfd increment and the exclusive owner.
// The two saved Linux kernel sigaction records follow at 32 and 64.
fn signal_install(sig: i64, saved: i64) -> i64 {
    // SA_RESTART | SA_RESTORER. Block both signals in the handler.
    var action: i64[4] = [signal_address(1),0x14000000,signal_address(2),0x4002];
    var old: i64[4] = [0;4];
    let rc = sys_sigaction(sig,action,old,8);
    if rc == 0 { for i in 4 { buffer_set(saved+8*i,old[i]); } }
    return rc;
}

fn signal_restore(sig: i64, saved: i64) -> i64 {
    var current: i64[4] = [0;4];
    let rc = sys_getaction(sig,0,current,8);
    if rc < 0 || current[0] != signal_address(1) { return rc; }
    var old: i64[4] = [0;4];
    for i in 4 { old[i] = buffer_get(saved+8*i); }
    return sys_sigaction(sig,old,current,8);
}

fn signal_release(p: i64, fd: i64) -> i64 {
    // A handler that has already loaded the fd must finish its write
    // before close can make that number available to an unrelated file.
    let _ = buffer_cas(p,(fd+1) as u64,0);
    while buffer_get(p+8) != 0 {}
    let rc = sys_close(fd);
    buffer_set(p+24,0);
    return rc;
}

export fn wt_shutdown_control(op: i64, fd: i64) -> i64 {
    let p = signal_address(0);
    if p == 0 { return -38; }
    if op == 0 {
        if buffer_cas(p+24,0,1) != 0 { return -16; }
        let event = sys_eventfd2(0,0x80800);
        if event < 0 { buffer_set(p+24,0); return event; }
        buffer_set(p+16,1);
        buffer_set(p,event+1);
        var rc = signal_install(2,p+32);
        if rc == 0 {
            rc = signal_install(15,p+64);
            if rc == 0 { return event; }
            let _ = signal_restore(2,p+32);
        }
        let _ = signal_release(p,event);
        return rc;
    }
    if fd < 0 || fd > 2147483647 || buffer_get(p) != fd+1 { return -9; }
    if op == 1 {
        var count: u8[8] = [0;8];
        loop {
            let rc = sys_read(fd,count);
            if rc == -4 { continue; }
            if rc == -11 { return 0; }
            if rc == 8 { return 1; }
            return if rc < 0 { rc } else { -5 };
        }
    }
    if op == 2 {
        let term = signal_restore(15,p+64);
        let intr = signal_restore(2,p+32);
        let closed = signal_release(p,fd);
        if term < 0 { return term; }
        return if intr < 0 { intr } else { closed };
    }
    if op == 3 {
        // Only the dispatcher changes its own inherited mask. A blocked
        // signal can then be delivered there on behalf of the process.
        var mask: u64[1] = [0x4002];
        var old: u64[1] = [0];
        return sys_sigprocmask(1,mask,old,8);
    }
    return -22;
}

// Only cancel a still-running direct child. A child remains waitable
// until reaped by the single listener, so its PID cannot be reused.
export fn wt_cancel_worker(pid: i64) -> i64 {
    if pid <= 0 { return -22; }
    var status: i32[1] = [0];
    loop {
        let rc = sys_wait4(pid,status,WAIT_CLONE|1,0);
        if rc == -4 { continue; }
        if rc != 0 { return rc; }
        let killed = sys_kill(pid,9);
        if killed < 0 && killed != -3 { return killed; }
        loop {
            let joined = sys_wait4(pid,status,WAIT_CLONE,0);
            if joined != -4 { return joined; }
        }
    }
}

export fn wt_request_worker(pid: i64, ptr: i64, size: i64) -> i64 {
    if pid > 0 {
        var status: i32[1] = [0];
        loop {
            let rc = sys_wait4(pid,status,WAIT_CLONE,0);
            if rc == -4 { continue; }
            if rc < 0 { return rc; }
            return status[0] as i64;
        }
    }
    // A worker with pid -1 starts the deadline watcher. Its two
    // input words are the control socket and timeout in nanoseconds.
    if pid == -1 && size == 16 {
        var config: u8[16] = [0;16];
        guest_copy(ptr,config);
        var control: i64 = 0;
        var timeout: i64 = 0;
        for i in 8 {
            control |= (config[i] as i64) << (8*i);
            timeout |= (config[8+i] as i64) << (8*i);
        }
        return watch_request(control,timeout);
    }
    if size != 4 || pid != 0 { return -22; }
    guest_check(ptr,4);
    var pair: u8[8] = [0;8];
    let rc = sys_socketpair(1,0x80005,0,pair);
    if rc < 0 { return rc; }
    let left = (pair[0] as i64) | ((pair[1] as i64)<<8) | ((pair[2] as i64)<<16) | ((pair[3] as i64)<<24);
    let right = (pair[4] as i64) | ((pair[5] as i64)<<8) | ((pair[6] as i64)<<16) | ((pair[7] as i64)<<24);
    let owner = sys_getpid();
    let child = sys_clone(0,0,0,0,0);
    if child == 0 {
        let _ = sys_close(left);
        // PR_SET_PDEATHSIG. Check for listener exit between fork and prctl.
        if sys_prctl(1,9,0,0,0) < 0 || sys_getppid() != owner { host_fail(); }
        guest_store(ptr,pair[4..]);
    } else {
        let _ = sys_close(right);
        if child < 0 { let _ = sys_close(left); }
        else { guest_store(ptr,pair[..4]); }
    }
    return child;
}

extern fn view_owner(control: i64) -> i64;
extern fn store_clone(control: i64, top: i64) -> i64;
extern fn store_advise(base: i64, size: i64, advice: i64) -> i64;

// Discard private anonymous pages before returning a stack to its pool.
export fn wt_store_discard(base: i64, size: i64) -> i64 {
    return store_advise(base,size,4);
}

// A returned reservation must have neither accessible nor resident guest
// pages. The caller unmaps the entire range on either failure.
export fn wt_store_recycle(base: i64) -> i64 {
    let span: i64 = 4328521728;
    if store_protect(base,span,0) != 0 { return -1; }
    return store_advise(base,span,4);
}

export fn wt_store_enter(ptr: i64, n: i64, resume: i64) -> i64 {
    if n < 512 { return -22; }
    guest_check(ptr,n);
    // Bit zero selects resume, bit five selects a joined worker, and
    // bit six enables fuel polling and bit seven selects a worker
    // with private signal handlers. Bits one through four carry the
    // private key. Keep the saved permissions on this host stack so a
    // parked guest can never restore another invocation's host mask.
    if resume < 0 || resume > 255 { return 0x7fff0005; }
    let flags = (resume&1) | ((resume&64)>>5);
    let key = (resume>>1)&15;
    let state = store_address(ptr);
    let recover = (resume&128) != 0;
    if (resume&62) == 0 && !recover { return store_switch(state,flags); }
    var saved: i64 = 0;
    var guest: i64 = 0;
    if key != 0 {
        if store_pku() != 1 { return 0x7fff0005; }
        saved = store_read_pkru();
        if (saved&3) != 0 { return 0x7fff0005; }
        guest = 0xfffffffc & ~(3 << (2*key));
    } else if (resume&32) != 0 { return 0x7fff0005; }
    if recover || (resume&32) != 0 {
        // The parent retains its original mask. Do not retry a failed
        // handoff on the parent or reuse a possibly modified guest stack.
        let control = alloc_buffer(VIEW_THREAD_BYTES);
        if control <= 0 { return 0x7fff0005; }
        buffer_set(control+8,0x7fff0006);
        buffer_set(control+16,guest);
        buffer_set(control+24,state);
        buffer_set(control+32,flags);
        buffer_set(control+40,view_tid());
        buffer_set(control+80,recover as i64);
        if store_protect(control+4096,4096,0) != 0 {
            let _ = free_buffer(control,VIEW_THREAD_BYTES);
            return 0x7fff0005;
        }
        let tid = store_clone(control,control+VIEW_THREAD_BYTES);
        if tid < 0 {
            let _ = free_buffer(control,VIEW_THREAD_BYTES);
            return 0x7fff0006;
        }
        let status = wt_view_join(control);
        if recover {
            // The cleared join word protects the mapping lifetime, even
            // if another thread reaps this child. Reap only our own PID.
            var code: i32[1] = [0];
            var joined = sys_wait4(tid,code,WAIT_CLONE,0);
            while joined == -4 { joined = sys_wait4(tid,code,WAIT_CLONE,0); }
            if joined != tid || code[0] != 0 { return 0x7fff0006; }
        }
        return status;
    }
    store_write_pkru(guest);
    let result = store_switch(state,flags);
    store_write_pkru(saved);
    return result;
}

// Reserve 4 GiB by default plus a 32 MiB guard. Only committed pages
// are accessible. Growing memory never changes its base.
export fn wt_store_memory(base: i64, size: i64) -> i64 {
    return store_memory(base,size,0);
}

fn store_memory(base: i64, size: i64, key: i64, capacity: i64 = 4294967296) -> i64 {
    if capacity < 4294967296 || capacity > 68719476736 || size < 0 || size > capacity { return -22; }
    let reserve = capacity+33554432;
    var addr = base;
    if addr == 0 {
        addr = alloc_buffer(reserve);
        if addr <= 0 { return addr; }
        if store_protect(addr,reserve,0) != 0 { let _ = free_buffer(addr,reserve); return -12; }
    }
    if size > 0 && (if key == 0 { store_protect(addr,size,3) } else { store_pkey_protect(addr,size,3,key) }) != 0 {
        if base == 0 { let _ = free_buffer(addr,reserve); }
        return -12;
    }
    return addr;
}

extern fn store_watch(base: i64, control: i64, seconds: i64, nanos: i64) -> i64;

export fn wt_store_timer(timeout: i64) -> i64 {
    if timeout < 0 { return -22; }
    return watch_request(-1,timeout);
}

fn watch_request(control: i64, timeout: i64) -> i64 {
    let base = alloc_buffer(65536);
    if base <= 0 { return base; }
    let seconds = if timeout < 0 { -1 } else { timeout/1000000000 };
    let result = store_watch(base,control,seconds,timeout%1000000000);
    if result < 0 { let _ = free_buffer(base,65536); return result; }
    return base;
}

// The runner and the C host pin the cache directory once per compilation.
// Only the C host takes its directory directly from the embedding application.
extern fn sys_geteuid() -> i64;

fn existing_cache_dir(path: u8[4096]&, end: i64, embedding: bool) -> i64 {
    if !embedding { return open_granted(path,end,0xb0000,0,false); }
    var how: i64[3] = [0xb0000,0,0];
    let saved = path[end];
    path[end] = 0;
    let fd = sys_openat2(-100,path,how,24);
    path[end] = saved;
    return fd;
}

fn owned_cache_inode(fd: i64, directory: bool) -> i64 {
    var st: i64[18] = [0;18];
    let rc = sys_fstat(fd,st);
    if rc < 0 { return rc; }
    let kind = st[3] & 0xf000;
    if kind == 0xa000 { return -40; }
    if kind != (if directory { 0x4000 } else { 0x8000 }) { return -20; }
    if ((st[3] >> 32) & 0xffffffff) != sys_geteuid() { return -13; }
    if directory {
        if (st[3] & 511) != 448 { return sys_fchmod(fd,448); }
    } else if (st[3] & 18) != 0 { return -13; }
    return 0;
}

export fn wt_cache_dir(ptr: i64, size: i64, embedding: i64) -> i64 {
    var path: u8[4096] = [0;4096];
    let n = normalize(ptr,size,true,path);
    if n <= 1 { return -22; }
    // Locate the nearest available parent, then create missing directories
    // relative to pinned descriptors. Never follow the terminal component.
    var pos = n;
    var dir: i64 = -1;
    while dir < 0 {
        while pos > 1 && path[pos-1] != '/' { pos -= 1; }
        if pos > 1 { pos -= 1; }
        dir = existing_cache_dir(path,pos,embedding != 0);
        if pos == 1 && dir < 0 { return dir; }
    }
    while pos < n {
        if path[pos] == '/' { pos += 1; }
        let start = pos;
        while pos < n && path[pos] != '/' { pos += 1; }
        var name: u8[256] = [0;256];
        for i in pos-start { name[i] = path[start+i]; }
        var next = sys_openat(dir,name,0xb0000,0);
        if next == -2 {
            let rc = sys_mkdirat(dir,name,448);
            if rc == 0 || rc == -17 { next = sys_openat(dir,name,0xb0000,0); }
            else { next = rc; }
        }
        if next == -20 {
            let check = sys_openat(dir,name,0x2a0000,0);
            if check >= 0 {
                var st: i64[18] = [0;18];
                if sys_fstat(check,st) == 0 && (st[3] & 0xf000) == 0xa000 { next = -40; }
                let _ = sys_close(check);
            }
        }
        let _ = sys_close(dir);
        if next < 0 { return next; }
        dir = next;
    }
    let status = owned_cache_inode(dir,true);
    if status < 0 { let _ = sys_close(dir); return status; }
    return dir;
}

// An empty input opens an existing entry for bounded reading. Otherwise
// publish a new, read-only envelope with a single rename in the same directory.
export fn wt_cache_entry(dir: i64, ptr: i64, len: i64, src: i64, size: i64) -> i64 {
    if len != 64 || size < 0 || size > 536870912 { return -22; }
    var name: u8[256] = [0;256];
    guest_copy(ptr,name[..len]);
    for i in len {
        let c = name[i];
        if (c < '0' || c > '9') && (c < 'a' || c > 'f') { return -22; }
    }
    let ext = ".wtaot";
    for i in ext.len { name[len+i] = ext[i]; }
    if size != 0 {
        guest_check(src,size);
        return if atomic_replace(dir,name,src,size,true) == 0 { 0 } else { -1 };
    }
    let fd = sys_openat(dir,name,0xa0800,0);
    if fd < 0 { return fd; }
    let check = owned_cache_inode(fd,false);
    if check < 0 { let _ = sys_close(fd); return check; }
    return fd;
}

// Only the trusted embedding linker can resolve these operations. The
// preceding page belongs to the reservation and holds its growth epoch.
extern fn alloc_shared_buffer(size: i64) -> i64;
extern fn store_read_pkru() -> i64;
extern fn store_write_pkru(mask: i64);
extern fn store_pku() -> i64;
extern fn store_pkey_protect(base: i64, size: i64, mode: i64, key: i64) -> i64;
extern fn store_pkey_alloc(flags: i64, access: i64) -> i64;
extern fn store_pkey_free(key: i64) -> i64;
extern fn store_remap(src: i64, old: i64, len: i64, flags: i64, dst: i64) -> i64;
extern fn store_exchange_byte(addr: i64, value: i64) -> i64;

export fn wt_view(op: i64, base: i64, n: i64, arg: i64) -> i64 {
    let reserve: i64 = 4294967296+4096;
    // Private direct-host views can exceed the shared memory32 reservation.
    if op == 30 { return store_memory(base,n,0,arg); }
    if base > 4096 && n >= 4294967296 && n < 68719476736 {
        if op == 3 { return buffer_byte(base+n); }
        if op == 4 { buffer_put(base+n,arg as! u8); return 0; }
    }
    if n < 0 || n > 4294967296 { return -22; }
    if op == 15 { return view_tid(); }
    if op == 28 {
        // Private join word, handback registers and parent wait stack.
        let control = alloc_buffer(65536);
        if control <= 0 { return -12; }
        if view_owner(control) == 1 { return 0; }
        let _ = free_buffer(control,65536);
        return -11;
    }
    if op == 29 {
        let control = view_owner(0);
        if control <= 0 { return -22; }
        return free_buffer(control,65536);
    }
    if op == 18 { return sys_getpid(); }
    if op == 23 { return sys_exit_group(arg); }
    // Store ABI mappings have a guard after the data, no view metadata.
    if op == 26 && arg >= 1 && arg <= 15 { return store_memory(base,n,arg); }
    if op == 27 && base > 4096 { return free_buffer(base,4328521728); }
    if op == 19 {
        if store_pku() != 1 { return -38; }
        return store_pkey_alloc(0,0);
    }
    if op == 21 && store_pku() == 1 { return store_read_pkru(); }
    if op == 22 && (n&3) == 0 && n <= 0xffffffff && store_pku() == 1 {
        store_write_pkru(n);
        return 0;
    }
    if op == 20 && n >= 1 && n <= 15 { return store_pkey_free(n); }
    if op == 12 { view_fence(); return 0; }
    if op == 13 {
        let control = view_control();
        if control == 0 { return 0; }
        if n == 0 { return 1; }
        if n <= 4 { return buffer_get(control+8+8*n); }
        if n == 5 { buffer_set(control+8,arg); return 1; }
        // The parent sets the same cancellation flag during execution
        // and atomic waits. Only the worker resets its own flag.
        if n == 6 { return buffer_get(control+80); }
        if n == 7 { buffer_set(control+80,0); return 1; }
        // Nobody reads this worker's memory after it ends, so it may unmap it itself, see x64_view_worker.
        if n == 8 { buffer_set(control+VIEW_PRIVATE,1); return 1; }
        return -22;
    }
    if op == 0 {
        let start = alloc_shared_buffer(reserve);
        if start <= 0 { return start; }
        // The guest may use one-byte pages. Only mprotect needs rounding.
        let committed = (n+4095)&-4096;
        let bytes = reserve-4096-committed;
        if bytes > 0 && store_protect(start+4096+committed,bytes,0) != 0 {
            let _ = free_buffer(start,reserve);
            return -12;
        }
        // The metadata page remains on the host key. Keep the key
        // after the shared descriptor so memory.grow tags new pages.
        if arg < 0 || arg > 15 || (arg != 0 && committed != 0 &&
            store_pkey_protect(start+4096,committed,3,arg) != 0) {
            let _ = free_buffer(start,reserve);
            return -12;
        }
        buffer_set(start+64,arg);
        buffer_set(start+8,n);
        return start+4096;
    }
    if base <= 4096 { return -22; }
    // A native command owns the whole mapping. Its metadata page begins
    // with an ABI 5 memory descriptor shared by all child Stores. Keep
    // the growth lock separate from the descriptor and publish the new
    // length only after the pages are accessible to every thread.
    if op == 24 {
        buffer_set(base-4096,base);
        buffer_set(base-4080,n);
        buffer_set(base-4072,arg);
        return 0;
    }
    if op == 25 {
        let lock = base-4064;
        view_lock(lock);
        let old = buffer_get(base-4088);
        var result = old;
        if old == arg && n > old {
            if store_protect(base,n,3) != 0 { result = -12; }
            else { buffer_set(base-4088,n); }
        }
        buffer_set(lock,0);
        return result;
    }
    if op == 1 {
        let key = buffer_get(base-4032);
        if n > 0 {
            let rc = if key == 0 { store_protect(base,n,3) } else { store_pkey_protect(base,n,3,key) };
            if rc != 0 { return -12; }
        }
        buffer_set(base-4096,buffer_get(base-4096)+1);
        buffer_set(base-4088,n);
        return 0;
    }
    if op == 2 { return buffer_get(base-4096); }
    if op == 3 { return buffer_byte(base+n); }
    if op == 4 { buffer_put(base+n,arg as! u8); return 0; }
    if op == 5 { return store_exchange_byte(base+n,arg); }
    if op == 6 {
        // Linux mremap with old_size zero duplicates a shared mapping.
        // Keep the destination's original pages until the alias closes.
        let saved = store_remap(arg,0,n,1,0);
        if saved <= 0 { return saved; }
        let alias = store_remap(base,0,n,3,arg);
        if alias != arg {
            if store_remap(saved,n,n,3,arg) != arg { host_fail(); }
            return -12;
        }
        return saved;
    }
    if op == 7 {
        if store_remap(base,n,n,3,arg) != arg { return -12; }
        return 0;
    }
    if op == 8 { return free_buffer(base-4096,reserve); }
    if op == 9 { return buffer_get(base-4088); }
    // Shared workers may have separate process page tables. Make the
    // sparse range accessible before publishing it, then use an atomic
    // logical size for bounds checks and concurrent memory.grow.
    if op == 10 {
        if store_protect(base,4294967296,3) != 0 { return -12; }
        buffer_set(base-4080,n);
        return 0;
    }
    if op == 11 {
        if arg < n || arg > buffer_get(base-4080) { return -12; }
        return buffer_cas(base-4088,n as u64,arg as u64) as i64;
    }
    if op == 14 { buffer_set(base+80,1); return 0; }
    // Immutable memory descriptor published before spawning any workers.
    if op == 16 && n <= 4 { buffer_set(base-4072+8*n,arg); return 0; }
    if op == 17 && n <= 4 { return buffer_get(base-4072+8*n); }
    return -22;
}

// The CLI launcher grants the full filesystem. Preserve the kernel's
// path and errno semantics in that case, including /dev/stdin, symlinks
// and parent components. A narrower grant still uses the shared resolver.
fn cli_open(ptr: i64, len: i64, flags: i64 = 0x80000) -> i64 {
    let root = grant_fd(0);
    if root < 0 { return -13; }
    var path: u8[4096] = [0; 4096];
    let directory = (flags & 0x10000) != 0;
    if descriptor_path(root,path) != 1 || path[0] != '/' {
        if directory && len == 0 {
            let n = sys_cwd(path);
            if n <= 0 { return -13; }
            return open_granted(path, n - 1, flags, 0, false);
        }
        return open_path(ptr, len, directory, flags, 0);
    }
    if len < 0 || len >= path.len { return -36; }
    if directory && len == 0 {
        path[0] = '.';
        path[1] = 0;
    } else {
        guest_copy(ptr, path[..len]);
        for i in len { if path[i] == 0 { return -22; } }
        path[len] = 0;
    }
    var how: i64[3] = [flags, 0, 0];
    return sys_openat2(-100,path,how,24);
}

// Keep the parent descriptor open across creation, fsync and rename.
// Preserve a trailing slash for the kernel's directory check at rename.
export fn wt_command_output(ptr: i64, len: i64, src: i64, size: i64) -> i64 {
    guest_check(ptr, len);
    guest_check(src, size);
    charge_output(size);
    if len <= 0 { return 2; }
    if len >= 4096 { return 36; }
    var path: u8[4096] = [0; 4096];
    guest_copy(ptr, path[..len]);
    var end = len;
    while end > 0 && path[end - 1] == '/' { end -= 1; }
    if end == 0 { return 0x2000 + 16; }
    var start = end;
    while start > 0 && path[start - 1] != '/' { start -= 1; }
    let dir = cli_open(ptr, start, 0x290000); // O_PATH | O_DIRECTORY | O_CLOEXEC
    if dir < 0 { return -dir; }
    var name: u8[256] = [0; 256];
    let count = end - start;
    if count >= name.len || (end < len && count + 1 == name.len) {
        let _ = sys_close(dir);
        return 0x2000 + (if count >= name.len { 36 } else { 20 });
    }
    for i in count {
        if path[start + i] == 0 { let _ = sys_close(dir); return 0x2000 + 22; }
        name[i] = path[start + i];
    }
    if end < len { name[count] = '/'; }
    let status = atomic_replace(dir, name, src, size);
    let _ = sys_close(dir);
    return status;
}

fn store_u64le(dst: i64, value: u64) {
    var bytes: u8[8] = [0; 8];
    for i in 8 { bytes[i] = (value >> ((8 * i) as u32)) as! u8; }
    guest_store(dst, bytes);
}

fn read_pinned_fd(fd: i64, size_hint: i64, limit: i64, control: i64, out_total: i64&) -> i64 {
    // Small inputs fit on the support stack. For larger files, batch
    // appends into a reusable buffer, including growth after fstat.
    var data: u8[4096] = [0; 4096];
    let capacity = if size_hint > 1048576 { 1048576 } else { size_hint + 1 };
    let buf = if size_hint > data.len { alloc_buffer(capacity) } else { 0 };
    var total: i64 = 0;
    var rc: i64 = 0;
    loop {
        let left = limit - total + 1;
        let room = if buf > 0 { capacity } else { data.len };
        let want = if left < room { left } else { room };
        let n = if buf > 0 { pread_buffer(fd, buf, want, total) }
                else { sys_pread(fd, data[..want], total) };
        if n == -4 { continue; }
        if n <= 0 { rc = n; break; }
        if n == left { rc = -10002; break; }
        if buf > 0 { append_buffer(control, buf, n); }
        else { guest_append(control, data[..n]); }
        total += n;
    }
    if buf > 0 { let _ = free_buffer(buf, capacity); }
    out_total = total;
    return rc;
}

// Open a regular file without blocking on FIFOs or acquiring a controlling
// terminal. Keep any inherited /proc/self/fd/N offset intact via pread on
// the newly opened file description.
export fn wt_aot_read(ptr: i64, len: i64, meta: i64, mlen: i64, limit: i64, control: i64) -> i64 {
    if mlen != 8 || limit < 0 { return -22; }
    guest_check(meta, 8);
    store_u64le(meta, 0);
    let fd = cli_open(ptr, len, 0x80900); // O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOCTTY
    if fd < 0 { return fd; }
    var stat: i64[18] = [0; 18];
    let st = sys_fstat(fd, stat);
    if st < 0 {
        let _ = sys_close(fd);
        return st;
    }
    if (stat[3] & 0xf000) != 0x8000 {
        let _ = sys_close(fd);
        return -10001;
    }
    if stat[6] < 0 || stat[6] > limit {
        store_u64le(meta, stat[6] as! u64);
        let _ = sys_close(fd);
        return -10002;
    }
    var total: i64 = 0;
    let rc = read_pinned_fd(fd, stat[6], limit, control, total);
    let _ = sys_close(fd);
    if rc == 0 { store_u64le(meta, total as! u64); }
    return rc;
}

fn write_all_direct(fd: i64, src: i64, size: i64) -> i64 {
    let base = store_address(src);
    var pos: i64 = 0;
    while pos < size {
        let rem = size - pos;
        let chunk = if rem > 0x7ffff000 { 0x7ffff000 } else { rem };
        let k = write_buffer(fd, base + pos, chunk);
        if k == -4 { continue; }
        if k <= 0 { return if k == 0 { -5 } else { k }; }
        pos += k;
    }
    return 0;
}

// Publish a direct native artifact atomically in the destination's pinned
// parent directory: exclusive 0600 temp file, direct write, fchmod 0755,
// close, renameat. Cleans up temp on any failure, preserving any existing dest.
export fn wt_aot_write(ptr: i64, len: i64, src: i64, size: i64) -> i64 {
    guest_check(ptr, len);
    guest_check(src, size);
    charge_output(size);
    if len <= 0 { return -2; }
    if len >= 4096 { return -36; }
    var path: u8[4096] = [0; 4096];
    guest_copy(ptr, path[..len]);
    for i in len { if path[i] == 0 { return -22; } }
    var end = len;
    while end > 0 && path[end - 1] == '/' { end -= 1; }
    if end == 0 { return -21; }
    var start = end;
    while start > 0 && path[start - 1] != '/' { start -= 1; }
    let dir = cli_open(ptr, start, 0x290000); // O_PATH | O_DIRECTORY | O_CLOEXEC
    if dir < 0 { return dir; }
    var name: u8[256] = [0; 256];
    let count = end - start;
    if count >= name.len || (end < len && count + 1 == name.len) {
        let _ = sys_close(dir);
        return if count >= name.len { -36 } else { -20 };
    }
    for i in count { name[i] = path[start + i]; }
    if end < len { name[count] = '/'; }
    var tmp: u8[256] = [0; 256];
    let prefix = ".wtime-aot-";
    let digits = "0123456789abcdef";
    for i in prefix.len { tmp[i] = prefix[i]; }
    var bytes: u8[8] = [0; 8];
    var rc: i64 = -17;
    for _ in 64 {
        if !random_fill(bytes) { rc = -5; break; }
        for i in bytes.len {
            tmp[prefix.len + i * 2] = digits[bytes[i] >> 4];
            tmp[prefix.len + i * 2 + 1] = digits[bytes[i] & 15];
        }
        var same = true;
        for i in prefix.len + 17 {
            if tmp[i] != name[i] { same = false; break; }
        }
        if same { continue; }
        let fd = sys_openat(dir, tmp, 0xa00c1, 384); // O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600
        if fd == -17 { continue; }
        if fd < 0 { rc = fd; break; }
        rc = write_all_direct(fd, src, size);
        if rc == 0 {
            rc = sys_fchmod(fd, 493); // 0755
            while rc == -4 { rc = sys_fchmod(fd, 493); }
        }
        let closed = sys_close(fd);
        if rc == 0 { rc = closed; }
        if rc == 0 { rc = sys_renameat(dir, tmp, dir, name); }
        if rc != 0 { let _ = sys_unlinkat(dir, tmp, 0); }
        break;
    }
    let _ = sys_close(dir);
    return rc;
}

fn store_cache_info(dst: i64, uid: i64, euid: i64, mode: i64) {
    store_u64le(dst, uid as! u64);
    store_u64le(dst + 8, euid as! u64);
    store_u64le(dst + 16, mode as! u64);
}

fn next_path_component(buf: const u8[4096]&, len: i64, pos: i64&) -> i64, i64 {
    while pos < len {
        while pos < len && buf[pos] == '/' { pos += 1; }
        let s = pos;
        while pos < len && buf[pos] != '/' { pos += 1; }
        if pos > s && !(pos - s == 1 && buf[s] == '.') { return s, pos; }
    }
    return -1, -1;
}

fn check_trusted_ancestor(st: const i64[18]&, euid: i64) -> i64 {
    let uid = (st[3] >> 32) & 0xffffffff;
    if uid != 0 && uid != euid { return -20007; }
    let mode = st[3] & 0xfff;
    // Reject non-sticky group/world-writable ancestors (0o022 without 0o1000).
    if (mode & 0x12) != 0 && (mode & 0x200) == 0 { return -20008; }
    return 0;
}

// Enforce an owner-controlled (0700), symlink-free private cache directory
// hierarchy with pinned directory descriptors before creating any missing tail.
fn open_cache_dir(ptr: i64, len: i64, out_control: i64, info: i64, ilen: i64) -> i64 {
    if ilen != 24 { return -22; }
    guest_check(ptr, len);
    guest_check(info, 24);
    store_cache_info(info, 0, 0, 0);
    let root = grant_fd(0);
    if root < 0 { return -13; }
    var raw: u8[4096] = [0; 4096];
    if descriptor_path(root, raw) != 1 || raw[0] != '/' { return -13; }
    if len <= 0 { return -20001; }
    if len >= raw.len { return -36; }
    guest_copy(ptr, raw[..len]);
    var scan: i64 = 0;
    while scan < len {
        while scan < len && raw[scan] == '/' { scan += 1; }
        let s = scan;
        while scan < len && raw[scan] != '/' {
            if raw[scan] == 0 { return -22; }
            scan += 1;
        }
        if scan - s == 2 && raw[s] == '.' && raw[s + 1] == '.' { return -20002; }
    }
    var abs: u8[4096] = [0; 4096];
    var abs_len: i64 = 0;
    if raw[0] == '/' {
        for i in len { abs[i] = raw[i]; }
        abs_len = len;
    } else {
        let cwd_n = sys_cwd(abs) - 1;
        if cwd_n <= 0 || cwd_n + 1 + len >= abs.len { return -36; }
        var p = cwd_n;
        if abs[p - 1] != '/' { abs[p] = '/'; p += 1; }
        for i in len { abs[p + i] = raw[i]; }
        abs_len = p + len;
    }
    var pos: i64 = 0;
    var s, e = next_path_component(abs, abs_len, pos);
    if s < 0 { return -20003; }

    var slash: u8[256] = [0; 256];
    slash[0] = '/';
    var dir = sys_openat(-100, slash, 0x290000, 0); // O_PATH | O_DIRECTORY | O_CLOEXEC
    if dir < 0 { return dir; }
    let euid = sys_geteuid();
    var st: i64[18] = [0; 18];
    let rst = sys_fstat(dir, st);
    if rst < 0 { let _ = sys_close(dir); return rst; }
    let r_anc = check_trusted_ancestor(st, euid);
    if r_anc != 0 {
        store_cache_info(info, (st[3] >> 32) & 0xffffffff, euid, st[3] & 0xfff);
        guest_append(out_control, slash[..1]);
        let _ = sys_close(dir);
        return r_anc;
    }

    var built: u8[4096] = [0; 4096];
    var built_len: i64 = 0;
    var comp: u8[256] = [0; 256];
    var in_missing = false;
    while s >= 0 {
        let comp_len = e - s;
        if comp_len >= comp.len || built_len + 1 + comp_len >= built.len {
            let _ = sys_close(dir);
            return -36;
        }
        for i in comp_len { comp[i] = abs[s + i]; }
        comp[comp_len] = 0;
        built[built_len] = '/';
        built_len += 1;
        for i in comp_len { built[built_len + i] = abs[s + i]; }
        built_len += comp_len;
        let ns, ne = next_path_component(abs, abs_len, pos);
        let is_last = ns < 0;

        if !in_missing {
            var child = sys_openat(dir, comp, 0x2a0000, 0); // O_PATH | O_NOFOLLOW | O_CLOEXEC
            if child == -2 {
                in_missing = true;
            } else if child < 0 {
                guest_append(out_control, built[..built_len]);
                let _ = sys_close(dir);
                return child;
            } else {
                let st_rc = sys_fstat(child, st);
                if st_rc < 0 {
                    guest_append(out_control, built[..built_len]);
                    let _ = sys_close(child);
                    let _ = sys_close(dir);
                    return st_rc;
                }
                let kind = st[3] & 0xf000;
                let mode = st[3] & 0xfff;
                let uid = (st[3] >> 32) & 0xffffffff;
                if kind == 0xa000 {
                    let _ = sys_close(child);
                    if uid != 0 {
                        guest_append(out_control, built[..built_len]);
                        let _ = sys_close(dir);
                        return -20004;
                    }
                    if is_last {
                        let _ = sys_close(dir);
                        return -20005;
                    }
                    // Root-owned ancestor symlink: follow into target directory and verify it.
                    let target = sys_openat(dir, comp, 0x90000, 0);
                    if target < 0 {
                        guest_append(out_control, built[..built_len]);
                        let _ = sys_close(dir);
                        return target;
                    }
                    let t_st = sys_fstat(target, st);
                    if t_st < 0 || (st[3] & 0xf000) != 0x4000 {
                        guest_append(out_control, built[..built_len]);
                        let _ = sys_close(target);
                        let _ = sys_close(dir);
                        return if t_st < 0 { t_st } else { -20006 };
                    }
                    let anc = check_trusted_ancestor(st, euid);
                    if anc != 0 {
                        store_cache_info(info, (st[3] >> 32) & 0xffffffff, euid, st[3] & 0xfff);
                        guest_append(out_control, built[..built_len]);
                        let _ = sys_close(target);
                        let _ = sys_close(dir);
                        return anc;
                    }
                    let _ = sys_close(dir);
                    dir = target;
                    s = ns; e = ne;
                    continue;
                }
                if kind != 0x4000 {
                    let _ = sys_close(child);
                    let _ = sys_close(dir);
                    guest_append(out_control, built[..built_len]);
                    return -20006;
                }
                if !is_last {
                    let anc = check_trusted_ancestor(st, euid);
                    if anc != 0 {
                        store_cache_info(info, uid, euid, mode);
                        guest_append(out_control, built[..built_len]);
                        let _ = sys_close(child);
                        let _ = sys_close(dir);
                        return anc;
                    }
                    let _ = sys_close(dir);
                    dir = child;
                    s = ns; e = ne;
                    continue;
                }
                if uid != euid {
                    store_cache_info(info, uid, euid, mode);
                    let _ = sys_close(child);
                    let _ = sys_close(dir);
                    return -20009;
                }
                if (mode & 0x12) != 0 {
                    store_cache_info(info, uid, euid, mode);
                    let _ = sys_close(child);
                    let _ = sys_close(dir);
                    return -20010;
                }
                if (mode & 0x3f) != 0 {
                    let real_fd = sys_openat(dir, comp, 0xb0000, 0);
                    if real_fd < 0 {
                        let _ = sys_close(child);
                        let _ = sys_close(dir);
                        return real_fd;
                    }
                    var st2: i64[18] = [0; 18];
                    if sys_fstat(real_fd, st2) < 0 || st2[0] != st[0] || st2[1] != st[1] ||
                       ((st2[3] >> 32) & 0xffffffff) != euid || (st2[3] & 0x12) != 0 {
                        let _ = sys_close(real_fd);
                        let _ = sys_close(child);
                        let _ = sys_close(dir);
                        return -20011;
                    }
                    var ch = sys_fchmod(real_fd, 448); // 0700
                    while ch == -4 { ch = sys_fchmod(real_fd, 448); }
                    if ch < 0 || sys_fstat(real_fd, st2) < 0 || (st2[3] & 0x3f) != 0 ||
                       ((st2[3] >> 32) & 0xffffffff) != euid {
                        let _ = sys_close(real_fd);
                        let _ = sys_close(child);
                        let _ = sys_close(dir);
                        return if ch < 0 { ch } else { -20011 };
                    }
                    let _ = sys_close(child);
                    child = real_fd;
                }
                let _ = sys_close(dir);
                dir = child;
                break;
            }
        }
        if in_missing {
            let mk = sys_mkdirat(dir, comp, 448); // 0700
            if mk < 0 && mk != -17 {
                guest_append(out_control, built[..built_len]);
                let _ = sys_close(dir);
                return mk;
            }
            let child = sys_openat(dir, comp, 0xb0000, 0); // O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC
            if child < 0 {
                guest_append(out_control, built[..built_len]);
                let _ = sys_close(dir);
                return child;
            }
            let st_rc = sys_fstat(child, st);
            if st_rc < 0 {
                guest_append(out_control, built[..built_len]);
                let _ = sys_close(child);
                let _ = sys_close(dir);
                return st_rc;
            }
            let mode = st[3] & 0xfff;
            let uid = (st[3] >> 32) & 0xffffffff;
            if (st[3] & 0xf000) != 0x4000 || uid != euid || (mode & 0x12) != 0 {
                guest_append(out_control, built[..built_len]);
                let _ = sys_close(child);
                let _ = sys_close(dir);
                return -20011;
            }
            if (mode & 0x3f) != 0 {
                var ch = sys_fchmod(child, 448);
                while ch == -4 { ch = sys_fchmod(child, 448); }
                if ch < 0 || sys_fstat(child, st) < 0 || (st[3] & 0x3f) != 0 {
                    guest_append(out_control, built[..built_len]);
                    let _ = sys_close(child);
                    let _ = sys_close(dir);
                    return if ch < 0 { ch } else { -20011 };
                }
            }
            let _ = sys_close(dir);
            dir = child;
            s = ns; e = ne;
        }
    }
    let canon_n = descriptor_path(dir, raw);
    if canon_n <= 1 || raw[0] != '/' { let _ = sys_close(dir); return -20003; }
    guest_append(out_control, raw[..canon_n]);
    return dir;
}

export fn wt_aot_cache_dir(ptr: i64, len: i64, out_control: i64, info: i64, ilen: i64) -> i64 {
    let dir = open_cache_dir(ptr,len,out_control,info,ilen);
    if dir < 0 { return dir; }
    let _ = sys_close(dir);
    return 0;
}

fn copy_leaf_name(ptr: i64, len: i64, out: u8[256]&) -> bool {
    if len <= 0 || len >= 240 { return false; }
    guest_check(ptr, len);
    guest_copy(ptr, out[..len]);
    if out[0] == '.' && (len == 1 || (len == 2 && out[1] == '.')) { return false; }
    for i in len { if out[i] == 0 || out[i] == '/' { return false; } }
    out[len] = 0;
    return true;
}

fn append_sha_ext(name: const u8[256]&, len: i64, out: u8[256]&) {
    for i in len { out[i] = name[i]; }
    let ext = ".sha256";
    for i in ext.len { out[len + i] = ext[i]; }
    out[len + ext.len] = 0;
}

extern fn store_sha256_ni(state: i64, src: i64, blocks: i64) -> i64;

export fn wt_sha256_blocks(state_ptr: i64, state_len: i64, src_ptr: i64, src_len: i64) -> i64 {
    if state_len != 32 || src_len < 64 { return 0; }
    let blocks = src_len >> 6;
    guest_check(state_ptr, 32);
    guest_check(src_ptr, blocks << 6);
    return store_sha256_ni(store_address(state_ptr), store_address(src_ptr), blocks);
}

fn shani_hash_host_buf(st_addr: i64, tail_addr: i64, data_addr: i64, len: i64, out_addr: i64) {
    let iv = "\x67\xe6\x09\x6a\x85\xae\x67\xbb\x72\xf3\x6e\x3c\x3a\xf5\x4f\xa5\x7f\x52\x0e\x51\x8c\x68\x05\x9b\xab\xd9\x83\x1f\x19\xcd\xe0\x5b";
    for i in 32 { buffer_put(st_addr + i, iv[i]); }
    let n64 = len & ~63;
    if n64 > 0 { let _ = store_sha256_ni(st_addr, data_addr, n64 >> 6); }
    let rem = len - n64;
    if rem > 0 { store_copy(tail_addr, data_addr + n64, rem); }
    var tlen = rem;
    buffer_put(tail_addr + tlen, 0x80);
    tlen += 1;
    let final_len: i64 = if tlen <= 56 { 64 } else { 128 };
    while tlen < final_len - 8 {
        buffer_put(tail_addr + tlen, 0);
        tlen += 1;
    }
    let bits: u64 = (len as u64) * 8;
    for i in 8 {
        buffer_put(tail_addr + final_len - 8 + i, (bits >> ((56 - i * 8) as u32)) as! u8);
    }
    let _ = store_sha256_ni(st_addr, tail_addr, final_len >> 6);
    for w in 8 {
        let base = w * 4;
        buffer_put(out_addr + base + 0, buffer_byte(st_addr + base + 3));
        buffer_put(out_addr + base + 1, buffer_byte(st_addr + base + 2));
        buffer_put(out_addr + base + 2, buffer_byte(st_addr + base + 1));
        buffer_put(out_addr + base + 3, buffer_byte(st_addr + base + 0));
    }
}

fn shani_verify_pinned_art(art_fd: i64, size_hint: i64, sha_buf: const u8[:]) -> i64 {
    if size_hint <= 0 || size_hint > 32768000 || store_sha256_ni(0, 0, 0) != 1 { return -1; }
    let scratch_sz: i64 = 266400;
    let buf = alloc_buffer(scratch_sz);
    if buf <= 0 { return -1; }
    let st_addr = buf + 262144;
    let tail_addr = buf + 262176;
    let tree_addr = buf + 262304;
    var total: i64 = 0;
    var nleaves: i64 = 0;
    var eof = false;
    while !eof {
        var got: i64 = 0;
        while got < 262144 {
            let n = pread_buffer(art_fd, buf + got, 262144 - got, total + got);
            if n == -4 { continue; }
            if n < 0 { let _ = free_buffer(buf, scratch_sz); return 0; }
            if n == 0 { eof = true; break; }
            got += n;
        }
        if got == 0 { break; }
        if nleaves >= 126 {
            let _ = free_buffer(buf, scratch_sz);
            return -1;
        }
        shani_hash_host_buf(st_addr, tail_addr, buf, got, tree_addr + 26 + nleaves * 32);
        nleaves += 1;
        total += got;
    }
    if total <= 0 { let _ = free_buffer(buf, scratch_sz); return 0; }
    let hex = "0123456789abcdef";
    var digest_addr = tree_addr + 26;
    var off: i64 = 0;
    if total > 262144 {
        if sha_buf.len != 76 { let _ = free_buffer(buf, scratch_sz); return 0; }
        let pfx = "merkle256k:";
        for i in 11 {
            if sha_buf[i] != pfx[i] { let _ = free_buffer(buf, scratch_sz); return 0; }
        }
        let dom = "WTIME-MERKLE256K-1";
        for i in 18 { buffer_put(tree_addr + i, dom[i]); }
        let t64 = total as u64;
        for i in 8 { buffer_put(tree_addr + 18 + i, (t64 >> ((i * 8) as u32)) as! u8); }
        shani_hash_host_buf(st_addr, tail_addr, tree_addr, 26 + nleaves * 32, buf);
        digest_addr = buf;
        off = 11;
    } else {
        if sha_buf.len != 65 { let _ = free_buffer(buf, scratch_sz); return 0; }
    }
    var ok = sha_buf[off + 64] == 10;
    if ok {
        for i in 32 {
            let b = buffer_byte(digest_addr + i);
            if sha_buf[off + i * 2] != hex[b >> 4] || sha_buf[off + i * 2 + 1] != hex[b & 15] {
                ok = false;
                break;
            }
        }
    }
    let _ = free_buffer(buf, scratch_sz);
    return if ok { 2 } else { 0 };
}

// Verify entry directory (0700), artifact (0555), and sidecar (0444) ownership,
// types, and permissions on pinned descriptors, verifying via host SHA-NI when available
// (returning 2) or reading both payloads for guest digest verification (returning 1).
export fn wt_aot_cache_hit(dir_ptr: i64, dir_len: i64, key_ptr: i64, key_len: i64,
                           name_ptr: i64, name_len: i64, sha_control: i64, art_control: i64) -> i64 {
    var key: u8[256] = [0; 256];
    var name: u8[256] = [0; 256];
    if !copy_leaf_name(key_ptr, key_len, key) || !copy_leaf_name(name_ptr, name_len, name) { return 0; }
    let cache_fd = cli_open(dir_ptr, dir_len, 0xb0000);
    if cache_fd < 0 { return 0; }
    let euid = sys_geteuid();
    var st: i64[18] = [0; 18];
    if sys_fstat(cache_fd, st) < 0 || ((st[3] >> 32) & 0xffffffff) != euid || (st[3] & 0x3f) != 0 {
        let _ = sys_close(cache_fd);
        return 0;
    }
    let entry_fd = sys_openat(cache_fd, key, 0xb0000, 0);
    let _ = sys_close(cache_fd);
    if entry_fd < 0 { return 0; }
    if sys_fstat(entry_fd, st) < 0 || (st[3] & 0xf000) != 0x4000 ||
       ((st[3] >> 32) & 0xffffffff) != euid || (st[3] & 0xfff) != 448 {
        let _ = sys_close(entry_fd);
        return 0;
    }
    var sha_name: u8[256] = [0; 256];
    append_sha_ext(name, name_len, sha_name);
    let sha_fd = sys_openat(entry_fd, sha_name, 0xa0900, 0);
    if sha_fd < 0 { let _ = sys_close(entry_fd); return 0; }
    if sys_fstat(sha_fd, st) < 0 || (st[3] & 0xf000) != 0x8000 ||
       ((st[3] >> 32) & 0xffffffff) != euid || (st[3] & 0xfff) != 292 ||
       (st[6] != 65 && st[6] != 76) {
        let _ = sys_close(sha_fd);
        let _ = sys_close(entry_fd);
        return 0;
    }
    let art_fd = sys_openat(entry_fd, name, 0xa0900, 0);
    let _ = sys_close(entry_fd);
    if art_fd < 0 { let _ = sys_close(sha_fd); return 0; }
    if sys_fstat(art_fd, st) < 0 || (st[3] & 0xf000) != 0x8000 ||
       ((st[3] >> 32) & 0xffffffff) != euid || (st[3] & 0xfff) != 365 ||
       st[6] <= 0 || st[6] > 2147483647 {
        let _ = sys_close(art_fd);
        let _ = sys_close(sha_fd);
        return 0;
    }
    var sha_buf: u8[80] = [0; 80];
    var sha_total: i64 = 0;
    loop {
        let rem = 77 - sha_total;
        let n = sys_pread(sha_fd, sha_buf[sha_total..sha_total + rem], sha_total);
        if n == -4 { continue; }
        if n < 0 { let _ = sys_close(art_fd); let _ = sys_close(sha_fd); return 0; }
        if n == 0 { break; }
        sha_total += n;
        if sha_total > 76 { let _ = sys_close(art_fd); let _ = sys_close(sha_fd); return 0; }
    }
    let _ = sys_close(sha_fd);
    if sha_total != 65 && sha_total != 76 { let _ = sys_close(art_fd); return 0; }
    let fast_rc = shani_verify_pinned_art(art_fd, st[6], sha_buf[..sha_total]);
    if fast_rc >= 0 {
        let _ = sys_close(art_fd);
        return fast_rc;
    }
    guest_append(sha_control, sha_buf[..sha_total]);
    var art_total: i64 = 0;
    let rc = read_pinned_fd(art_fd, st[6], 2147483647, art_control, art_total);
    let _ = sys_close(art_fd);
    return if rc == 0 && art_total > 0 { 1 } else { 0 };
}

fn stage_immutable_file(dir: i64, prefix: const u8[:], src: i64, size: i64, mode: i64,
                        avoid: const u8[256]&, tmp_out: u8[256]&) -> i64 {
    let digits = "0123456789abcdef";
    for i in prefix.len { tmp_out[i] = prefix[i]; }
    var bytes: u8[8] = [0; 8];
    for _ in 64 {
        if !random_fill(bytes) { return -5; }
        for i in bytes.len {
            tmp_out[prefix.len + i * 2] = digits[bytes[i] >> 4];
            tmp_out[prefix.len + i * 2 + 1] = digits[bytes[i] & 15];
        }
        tmp_out[prefix.len + 16] = 0;
        var same = true;
        for i in prefix.len + 17 {
            if tmp_out[i] != avoid[i] { same = false; break; }
        }
        if same { continue; }
        let fd = sys_openat(dir, tmp_out, 0xa00c1, 384); // 0600 exclusive
        if fd == -17 { continue; }
        if fd < 0 { return fd; }
        var rc = write_all_direct(fd, src, size);
        if rc == 0 {
            rc = sys_fchmod(fd, mode);
            while rc == -4 { rc = sys_fchmod(fd, mode); }
        }
        let closed = sys_close(fd);
        if rc == 0 { rc = closed; }
        if rc != 0 { let _ = sys_unlinkat(dir, tmp_out, 0); }
        return rc;
    }
    return -17;
}

// Create/verify the 0700 entry directory and atomically publish immutable
// 0555 artifact + 0444 sidecar with rollback on partial failure.
export fn wt_aot_cache_publish(dir_ptr: i64, dir_len: i64, out_control: i64, info: i64, ilen: i64,
                               name_ptr: i64, name_len: i64, art_ptr: i64, art_len: i64,
                               sha_ptr: i64, sha_len: i64) -> i64 {
    guest_check(art_ptr, art_len);
    guest_check(sha_ptr, sha_len);
    charge_output(art_len);
    charge_output(sha_len);
    var name: u8[256] = [0; 256];
    if !copy_leaf_name(name_ptr, name_len, name) { return -22; }
    // Hold the checked directory until both renames have completed.
    let entry_fd = open_cache_dir(dir_ptr,dir_len,out_control,info,ilen);
    if entry_fd < 0 { return entry_fd; }
    var sha_name: u8[256] = [0; 256];
    append_sha_ext(name, name_len, sha_name);
    var tmp_art: u8[256] = [0; 256];
    var tmp_sha: u8[256] = [0; 256];
    var rc = stage_immutable_file(entry_fd, ".wtime-art-", art_ptr, art_len, 365, name, tmp_art); // 0555
    if rc != 0 { let _ = sys_close(entry_fd); return rc; }
    rc = stage_immutable_file(entry_fd, ".wtime-sha-", sha_ptr, sha_len, 292, sha_name, tmp_sha); // 0444
    if rc != 0 {
        let _ = sys_unlinkat(entry_fd, tmp_art, 0);
        let _ = sys_close(entry_fd);
        return rc;
    }
    rc = sys_renameat(entry_fd, tmp_art, entry_fd, name);
    if rc != 0 {
        let _ = sys_unlinkat(entry_fd, tmp_art, 0);
        let _ = sys_unlinkat(entry_fd, tmp_sha, 0);
        let _ = sys_close(entry_fd);
        return rc;
    }
    rc = sys_renameat(entry_fd, tmp_sha, entry_fd, sha_name);
    if rc != 0 {
        let _ = sys_unlinkat(entry_fd, tmp_sha, 0);
        let _ = sys_unlinkat(entry_fd, sha_name, 0);
        let _ = sys_unlinkat(entry_fd, name, 0);
    }
    let _ = sys_close(entry_fd);
    return rc;
}

// Apply a single Wasm atomic operation to one naturally aligned lane.
// The backing word is always mapped in full, even at the end of a
// one-byte-page memory. A failed CAS reloads adjacent lanes as well.
extern fn buffer_cas(addr: i64, old: u64, next: u64) -> u64;
extern fn view_fence();

export fn wt_view_atomic(base: i64, offset: u64, width: u64, kind: u32, arg: u64, replacement: u64) -> u64 {
    if base <= 4096 || (width != 1 && width != 2 && width != 4 && width != 8)
        || offset > 4294967296-width || (offset & (width-1)) != 0 { host_fail(); }
    let at = base + ((offset & ~7) as i64);
    let shift = ((offset & 7)*8) as u32;
    let mask: u64 = 0xffffffffffffffff >> (((8-width)*8) as u32);
    var word = buffer_get(at) as! u64;
    loop {
        let old = (word >> shift) & mask;
        if kind == 0 { return old; }
        var value = arg;
        if kind == 2 { value = old + arg; }
        else if kind == 3 { value = old - arg; }
        else if kind == 4 { value = old & arg; }
        else if kind == 5 { value = old | arg; }
        else if kind == 6 { value = old ^ arg; }
        else if kind == 8 {
            if old != (arg & mask) { return old; }
            value = replacement;
        }
        let next = (word & ~(mask << shift)) | ((value & mask) << shift);
        let seen = buffer_cas(at,word,next);
        if seen == word { return old; }
        word = seen;
    }
}

// The join word is cleared by Linux after the child has stopped using
// its stack. Keep the control page mapped until the joining thread has
// collected the result, the table reservation and the private Wasm heap.
extern fn view_tid() -> i64;
extern fn view_control() -> i64;
extern fn view_clone(control: i64, top: i64) -> i64;
extern fn view_futex(addr: i64, operation: i64, expected: i64, timeout: i64[2]&) -> i64;
const VIEW_THREAD_BYTES: i64 = 8388608 + 8192;
const VIEW_PRIVATE: i64 = 512; // also in x64_view_worker

export fn wt_view_spawn(job: i64, lane: i64, first: i64, second: i64) -> i64 {
    let control = alloc_buffer(VIEW_THREAD_BYTES);
    if control <= 0 { return control; }
    if store_protect(control+4096,4096,0) != 0 {
        let _ = free_buffer(control,VIEW_THREAD_BYTES);
        return -12;
    }
    buffer_set(control+8,-1);
    buffer_set(control+16,job);
    buffer_set(control+24,lane);
    buffer_set(control+32,first);
    buffer_set(control+40,second);
    let tid = view_clone(control,control+VIEW_THREAD_BYTES);
    if tid < 0 { let _ = free_buffer(control,VIEW_THREAD_BYTES); return tid; }
    return control;
}

export fn wt_view_join(control: i64) -> i64 {
    if control <= 0 { return -22; }
    var timeout: i64[2] = [1,0];
    loop {
        let tid = buffer_get(control);
        if tid == 0 { break; }
        let rc = view_futex(control,0,tid,timeout);
        if rc < 0 && rc != -4 && rc != -11 && rc != -110 { host_fail(); }
    }
    let result = buffer_get(control+8);
    if buffer_get(control+48) != 0 { let _ = free_buffer(buffer_get(control+48),buffer_get(control+56)); }
    if buffer_get(control+64) != 0 { let _ = free_buffer(buffer_get(control+64),buffer_get(control+72)); }
    let _ = free_buffer(control,VIEW_THREAD_BYTES);
    return result;
}

// Each blocked Linux thread lends a node from its own control page.
// Check the word and publish the waiter under the same lock as notify.
// Unlink before returning so no peer can access a joined worker.
// Wait32 and wait64 share the same address queue.
extern fn view_clock(clock: i64, stamp: i64[2]&) -> i64;

fn view_now() -> i64 {
    var stamp: i64[2] = [0;2];
    if view_clock(1,stamp) != 0 { host_fail(); }
    return stamp[0]*1000000000+stamp[1];
}

fn view_lock(lock: i64) {
    while buffer_cas(lock,0,1) != 0 {}
}

export fn wt_view_wait(base: i64, offset: u64, width: u64, expected: u64, timeout: i64) -> i64 {
    return wt_view_group_wait(base,offset,width,expected,timeout,0);
}

export fn wt_view_group_wait(base: i64, offset: u64, width: u64, expected: u64, timeout: i64, stop: i64) -> i64 {
    if base <= 4096 || offset > 4294967292 { return -22; }
    let lock = base-4096+64;
    let head = lock+8;
    let tail = lock+16;
    let control = view_control();
    var interval: i64[2] = [0;2];
    view_lock(lock);
    if width == 0 || width == 1 {
        // Width zero notifies up to 'expected' pending waiters. Width
        // one only observes registrations for the embedding host.
        var count: i64 = 0;
        var current = buffer_get(head);
        while current != 0 {
            if width == 0 && (count as u64) == expected { break; }
            let signal = current+8;
            current = buffer_get(current+16);
            if buffer_get(signal) != 1 || buffer_get(signal-8) != (offset as i64) { continue; }
            if width == 0 {
                buffer_set(signal,2);
                // The changed signal also prevents a late wait from parking.
                let _ = view_futex(signal,1,1,interval);
            }
            count += 1;
        }
        buffer_set(lock,0);
        return count;
    }
    if wt_view_atomic(base,offset,width,0,0,0) != expected {
        buffer_set(lock,0);
        return 1;
    }
    if timeout == 0 { buffer_set(lock,0); return 2; }
    let last = buffer_get(tail);
    // The main thread has no worker control page. Its node occupies
    // the reserved portion of this mapping's header. Each thread can
    // block on at most one instruction at a time.
    let node = if control != 0 { control+88 } else { base-4096+128 };
    let slot = node+8;
    buffer_set(node,offset as i64);
    buffer_set(slot,1);
    buffer_set(node+16,0);
    buffer_set(node+24,last);
    if last == 0 { buffer_set(head,node); }
    else { buffer_set(last+16,node); }
    buffer_set(tail,node);
    let begin = view_now();
    var result: i64 = 2;
    loop {
        if buffer_get(slot) == 2 { result = 0; break; }
        if (control != 0 && buffer_get(control+80) != 0) || (stop != 0 && buffer_get(stop) != 0) {
            result = -125;
            break;
        }
        let left = if timeout < 0 { 1000000000 } else { timeout-(view_now()-begin) };
        if left <= 0 { break; }
        // A cancellation token is separate from the memory's queue.
        let slice = if (control != 0 || stop != 0) && left > 5000000 { 5000000 } else { left };
        interval[0] = slice/1000000000;
        interval[1] = slice%1000000000;
        buffer_set(lock,0);
        let rc = view_futex(slot,0,1,interval);
        view_lock(lock);
        if rc < 0 && rc != -4 && rc != -11 && rc != -110 { result = rc; break; }
    }
    let prev = buffer_get(node+24);
    let next = buffer_get(node+16);
    if prev == 0 { buffer_set(head,next); }
    else { buffer_set(prev+16,next); }
    if next == 0 { buffer_set(tail,prev); }
    else { buffer_set(next+24,prev); }
    buffer_set(lock,0);
    return result;
}

// Ordered maps borrow an immutable input from the calling instance until
// all workers have joined. Only the private linker exposes these imports.
// The queue is followed by one 64-bit result per input position.
const MAP_HEADER: i64 = 40;

export fn wt_map_open(src: i64, size: i64, count: i64, batch: i64) -> i64 {
    if count < 1 || count > 0x7fffffff || batch < 1 || batch > 64 || size < 0 { return -22; }
    guest_check(src,size);
    let queue = alloc_buffer(MAP_HEADER+count*8);
    if queue <= 0 { return queue; }
    buffer_set(queue+8,batch);
    buffer_set(queue+16,count);
    buffer_set(queue+24,store_address(src));
    buffer_set(queue+32,size);
    return queue;
}

export fn wt_map_input(control: i64, queue: i64) -> i64 {
    let n = buffer_get(queue+32);
    if n < 0 { return -22; }
    if n > 0 { append_buffer(control, buffer_get(queue+24), n); }
    return n;
}

// Publish a completed batch and claim the next range. The ranges do
// not overlap, so only advancing the cursor requires an atomic update.
export fn wt_map_next(src: i64, len: i64, queue: i64, start: i64) -> i64 {
    let batch = buffer_get(queue+8);
    let count = buffer_get(queue+16);
    if start >= 0 {
        if start >= count || len != batch { return -2; }
        let n = if count-start < batch { count-start } else { batch };
        guest_check(src,n*8);
        store_copy(queue+MAP_HEADER+start*8,store_address(src),n*8);
    }
    var cursor = buffer_get(queue);
    while cursor < count {
        let seen = buffer_cas(queue,cursor as u64,(cursor+batch) as u64) as i64;
        if seen == cursor { return cursor; }
        cursor = seen;
    }
    return -1;
}

export fn wt_map_close(dst: i64, len: i64, queue: i64) -> i64 {
    let count = buffer_get(queue+16);
    if len == count {
        guest_check(dst,len*8);
        store_copy(store_address(dst),queue+MAP_HEADER,len*8);
    }
    let rc = free_buffer(queue,MAP_HEADER+count*8);
    return if len == count { rc } else { -22 };
}

// Variable-length byte blob exchange for parallel workers. Each worker owns a
// disjoint slot; raw buffer addresses never cross the guest boundary.
const BLOB_HEADER: i64 = 32;

export fn wt_blob_open(src: i64, size: i64, count: i64) -> i64 {
    if count < 1 || count > 256 || size < 0 { return -22; }
    guest_check(src, size);
    let h = alloc_buffer(BLOB_HEADER + count * 16);
    if h <= 0 { return h; }
    buffer_set(h, count);
    buffer_set(h + 8, store_address(src));
    buffer_set(h + 16, size);
    return h;
}

export fn wt_blob_input(control: i64, h: i64) -> i64 {
    let n = buffer_get(h + 16);
    if n < 0 { return -22; }
    if n > 0 { append_buffer(control, buffer_get(h + 8), n); }
    return n;
}

export fn wt_blob_put(src: i64, size: i64, h: i64, slot: i64) -> i64 {
    let count = buffer_get(h);
    if slot < 0 || slot >= count || size < 0 { return -22; }
    guest_check(src, size);
    let entry = h + BLOB_HEADER + slot * 16;
    if size == 0 {
        buffer_set(entry, 0);
        buffer_set(entry + 8, 0);
        return 0;
    }
    let cap = (size + 4095) & -4096;
    let buf = alloc_buffer(cap);
    if buf <= 0 { return -12; }
    store_copy(buf, store_address(src), size);
    buffer_set(entry, buf);
    buffer_set(entry + 8, size);
    return 0;
}

export fn wt_blob_take(control: i64, h: i64, slot: i64) -> i64 {
    let count = buffer_get(h);
    if slot < 0 || slot >= count { return -22; }
    let entry = h + BLOB_HEADER + slot * 16;
    let buf = buffer_get(entry);
    let size = buffer_get(entry + 8);
    if buf > 0 && size > 0 {
        append_buffer(control, buf, size);
        let _ = free_buffer(buf, (size + 4095) & -4096);
    }
    buffer_set(entry, 0);
    buffer_set(entry + 8, 0);
    return size;
}

export fn wt_blob_close(h: i64) -> i64 {
    let count = buffer_get(h);
    for i in 0..count {
        let entry = h + BLOB_HEADER + i * 16;
        let buf = buffer_get(entry);
        let size = buffer_get(entry + 8);
        if buf > 0 && size > 0 {
            let _ = free_buffer(buf, (size + 4095) & -4096);
        }
    }
    return free_buffer(h, BLOB_HEADER + count * 16);
}
