namespace wwasi;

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
extern fn command_timer(timeout: i64) -> i64 = "wt_store_timer";
