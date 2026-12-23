
fn open_path(ptr: i64, len: i64, directory: bool, flags: i64, mode: i64) -> i64 {
    guest_check(ptr, len);
    let quick = open_quick(ptr, len, flags, mode);
    if quick != -2 { return quick; }
    var path: u8[4096] = [0; 4096];
    let n = normalize(ptr, len, directory, path);
    if n < 0 { return -1; }
    return open_granted(path, n, flags, mode, false);
}

export fn gs_os_make_dir(ptr: i64, len: i64) -> i32 {
    var name: u8[256] = [0; 256];
    let dir = parent_fd(ptr, len, true, name);
    if dir < 0 { return gs_os_is_dir(ptr, len); }
    let rc = sys_mkdirat(dir, name, 511);
    let _ = sys_close(dir);
    if rc == -17 { return gs_os_is_dir(ptr, len); }
    return if rc == 0 { 1 } else { 0 };
}
