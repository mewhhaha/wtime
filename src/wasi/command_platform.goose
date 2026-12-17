namespace wwasi;

import wasi.store_unavailable;

// The bootstrap compiler does not provide directory handles.
fn native_preopen(path: const u8[:]) -> i64 {
    let _ = path;
    return -38;
}
fn native_open(path: const u8[:], fd: i64, flags: i64) -> i64 {
    let _ = path;
    let _ = fd;
    let _ = flags;
    return -38;
}
fn native_mutate(path: const u8[:], dest: const u8[:], fd: i64, other: i64, op: i64) -> i64 {
    let _ = path;
    let _ = dest;
    let _ = fd;
    let _ = other;
    let _ = op;
    return -38;
}
fn native_read(buf: u8[:], fd: i64, offset: i64, op: i64) -> i64 {
    let _ = buf;
    let _ = fd;
    let _ = offset;
    let _ = op;
    return -38;
}
fn native_write(buf: const u8[:], fd: i64, offset: i64, op: i64) -> i64 {
    let _ = buf;
    let _ = fd;
    let _ = offset;
    let _ = op;
    return -38;
}
fn native_ctl(fd: i64, op: i64, arg: i64) -> i64 {
    let _ = fd;
    let _ = op;
    let _ = arg;
    return -38;
}

fn native_readlink(parent: i64, path: const u8[:], fd: i64, out: u8[:]) -> i64 {
    return native_read(out,fd,0,2);
}
