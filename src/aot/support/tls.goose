
// Appended only to the private helper that links the Linux TLS runner.
// These capabilities are never present in the installed guest linker.
extern fn host_tls_address(offset: i64) -> i64;
extern fn host_tls_call(a: i64, b: i64, c: i64, d: i64, e: i64, symbol: i64) -> i64;

export fn wt_tls_address(ptr: i64, len: i64) -> i64 {
    guest_check(ptr,len);
    return host_tls_address(ptr);
}

export fn wt_tls_call(a: i64, b: i64, c: i64, d: i64, e: i64, symbol: i64) -> i64 {
    if symbol == -1 {
        // SSL_write uses write(2) on the connected socket. Suppress SIGPIPE
        // in this host thread so a closed peer becomes an ordinary I/O error.
        var mask: u64[1] = [0x1000];
        var old: u64[1] = [0];
        return sys_sigprocmask(0,mask,old,8);
    }
    return host_tls_call(a,b,c,d,e,symbol);
}

export fn wt_tls_pair(ptr: i64, size: i64) -> i64 {
    if size != 8 { return -22; }
    guest_check(ptr,8);
    var pair: u8[8] = [0;8];
    let rc = sys_socketpair(1,0x80801,0,pair);
    if rc == 0 { guest_store(ptr,pair); }
    return rc;
}
