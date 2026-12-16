namespace wwasi;

// Only the temporary compiler used to link trusted WASI runners has these imports.
// Descriptors never cross the component resource boundary.
extern fn native_cache_dir(path: const u8[:], embedding: i64) -> i64 = "wt_cache_dir";
extern fn native_cache_entry(dir: i64, name: const u8[:], data: const u8[:]) -> i64 = "wt_cache_entry";
extern fn native_preopen(path: const u8[:]) -> i64 = "wt_preopen";
extern fn native_open(path: const u8[:], fd: i64, flags: i64) -> i64 = "wt_open";
extern fn native_mutate(path: const u8[:], dest: const u8[:], fd: i64, other: i64, op: i64) -> i64 = "wt_mutate";
extern fn native_read(buf: u8[:], fd: i64, offset: i64, op: i64) -> i64 = "wt_read";
extern fn native_write(buf: const u8[:], fd: i64, offset: i64, op: i64) -> i64 = "wt_write";
extern fn native_ctl(fd: i64, op: i64, arg: i64) -> i64 = "wt_ctl";
extern fn native_reactor(op: i64, ep: i64, fd: i64, arg: i64, data: u8[:]) -> i64 = "wt_reactor";
extern fn native_socket(op: i64, fd: i64, arg: i64, data: u8[:]) -> i64 = "wt_socket";
extern fn native_send(fd: i64, data: const u8[:], to: const u8[:]) -> i64 = "wt_send";
extern fn native_recv(fd: i64, data: u8[:], from: u8[:]) -> i64 = "wt_recv";
extern fn native_request_worker(pid: i64, channel: u8[:]) -> i64 = "wt_request_worker";
extern fn native_shutdown_control(op: i64, handle: i64) -> i64 = "wt_shutdown_control";
extern fn native_shutdown_fd() -> i64 = "wt_shutdown_fd";
extern fn native_cancel_worker(pid: i64) -> i64 = "wt_cancel_worker";
extern fn native_parallelism() -> i64 = "wt_parallelism";
extern fn native_pool(fd: i64, op: i64) -> i64 = "wt_pool";

extern fn native_store_cpu() -> i64 = "wt_store_cpu";
extern fn native_store_image(data: const u8[:], desc: u8[:], rx: i64, end: i64, entry: i64) -> i64 = "wt_store_image";
extern fn native_store_recycle(base: i64) -> i64 = "wt_store_recycle";
extern fn native_store_discard(base: i64, size: i64) -> i64 = "wt_store_discard";
extern fn native_store_heap(size: i64) -> i64 = "wt_store_heap";
extern fn native_store_release(base: i64, size: i64) -> i64 = "wt_store_release";
extern fn native_store_frame(frame: u8[:]) -> i64 = "wt_store_frame";
extern fn native_store_enter(frame: u8[:], resume: i64) -> i64 = "wt_store_enter";
extern fn native_store_memory(base: i64, size: i64) -> i64 = "wt_store_memory";
extern fn native_store_sync(data: u32[:], addr: i64, write: i64) -> i64 = "wt_store_sync";
extern fn native_store_sync_page(data: u8[:], addr: i64, write: i64) -> i64 = "wt_store_sync_page";
