namespace wwasi;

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

fn native_store_cpu() -> i64 { return -38; }
fn native_store_image(data: const u8[:], desc: u8[:], rx: i64, end: i64, entry: i64) -> i64 { return -38; }
fn native_store_recycle(base: i64) -> i64 { return -38; }
fn native_store_discard(base: i64, size: i64) -> i64 { return -38; }
fn native_store_heap(size: i64) -> i64 { return -38; }
fn native_store_release(base: i64, size: i64) -> i64 { return -38; }
fn native_store_frame(frame: u8[:]) -> i64 { return -38; }
fn native_store_enter(frame: u8[:], resume: i64) -> i64 { return -38; }
fn native_store_memory(base: i64, size: i64) -> i64 { return -38; }
fn native_store_sync(data: u32[:], addr: i64, write: i64) -> i64 { return -38; }
fn native_store_sync_page(data: u8[:], addr: i64, write: i64) -> i64 { return -38; }
