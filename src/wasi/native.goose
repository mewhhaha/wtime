namespace wwasi;

import wasi.command_platform;

let CACHE_BUILD_ID: const u8[:] = "";
fn native_cache_dir(path: const u8[:], embedding: i64) -> i64 {
    let _ = path;
    let _ = embedding;
    return -38;
}
fn native_cache_entry(dir: i64, name: const u8[:], data: const u8[:]) -> i64 {
    let _ = dir;
    let _ = name;
    let _ = data;
    return -38;
}

fn native_reactor(op: i64, ep: i64, fd: i64, arg: i64, data: u8[:]) -> i64 { return -38; }
fn native_socket(op: i64, fd: i64, arg: i64, data: u8[:]) -> i64 {
    let _ = op;
    let _ = fd;
    let _ = arg;
    let _ = data;
    return -38;
}
fn native_send(fd: i64, data: const u8[:], to: const u8[:]) -> i64 {
    let _ = fd;
    let _ = data;
    let _ = to;
    return -38;
}
fn native_recv(fd: i64, data: u8[:], from: u8[:]) -> i64 {
    let _ = fd;
    let _ = data;
    let _ = from;
    return -38;
}
fn native_request_worker(pid: i64, channel: u8[:]) -> i64 {
    let _ = pid;
    let _ = channel;
    return -38;
}
fn native_shutdown_control(op: i64, handle: i64) -> i64 { return -38; }
fn native_shutdown_fd() -> i64 { return -38; }
fn native_cancel_worker(pid: i64) -> i64 { let _ = pid; return -38; }
fn native_parallelism() -> i64 { return 1; }
fn native_pool(fd: i64, op: i64) -> i64 { return -38; }
