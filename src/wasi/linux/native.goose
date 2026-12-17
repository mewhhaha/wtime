namespace wwasi;

import wasi.command_platform;

let SUPPORTS_RSYNC = true;

// Only the temporary compiler used to link trusted WASI runners has these imports.
// Descriptors never cross the component resource boundary.
extern fn native_cache_dir(path: const u8[:], embedding: i64) -> i64 = "wt_cache_dir";
extern fn native_cache_entry(dir: i64, name: const u8[:], data: const u8[:]) -> i64 = "wt_cache_entry";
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

fn close_native_pool(fd: i64) -> i64 { return native_ctl(fd,0,0); }
