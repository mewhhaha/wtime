namespace wwasi;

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
