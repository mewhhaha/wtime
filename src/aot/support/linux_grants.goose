
extern fn sys_readlink(name: u8[64]&, buf: u8[:]) -> i64;

let DIRENT_NAME: i64 = 19;

// Resolve each granted directory through its pinned fd. Use its absolute
// name only to choose the relative suffix for the kernel's openat2 call.
fn descriptor_path(fd: i64, buf: u8[:]) -> i64 {
    var link: u8[64] = [0; 64];
    let prefix = "/proc/self/fd/";
    for i in prefix.len { link[i] = prefix[i]; }
    var v = fd;
    var last = prefix.len;
    while v >= 10 { v /= 10; last += 1; }
    v = fd;
    while last >= prefix.len {
        link[last] = (48 + v % 10) as u8;
        last -= 1;
        v /= 10;
    }
    let n = sys_readlink(link, buf);
    if n <= 0 || n >= buf.len { return -1; }
    return n;
}

// The kernel confines the lookup. A concurrent rename asks for a retry.
fn open_beneath(fd: i64, relative: u8[4096]&, how: i64[3]&) -> i64 {
    for _ in 8 {
        let opened = sys_openat2(fd, relative, how, 24);
        if opened != -11 { return opened; }
    }
    return -1;
}

extern fn sys_fstatat(fd: i64, name: u8[4096]&, stat: i64[18]&, flags: i64) -> i64;

// Fills in what sys_fstat does for a path. It opens the path only when a grant
// is not the whole file system.
fn path_stat(ptr: i64, len: i64, directory: bool, stat: i64[18]&) -> bool {
    guest_check(ptr, len);
    let root = quick_name(ptr, len);
    if root >= 0 { return sys_fstatat(root, QUICK, stat, 0) == 0; }
    let fd = open_path(ptr, len, directory, 0x280000, 0); // O_PATH | O_CLOEXEC
    if fd < 0 { return false; }
    let rc = sys_fstat(fd, stat);
    let _ = sys_close(fd);
    return rc == 0;
}

fn path_mode(ptr: i64, len: i64, directory: bool) -> i64 {
    var stat: i64[18] = [0; 18];
    return if path_stat(ptr, len, directory, stat) { stat[3] & 0xffff } else { -1 };
}
