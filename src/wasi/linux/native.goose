namespace wwasi;

// Only the temporary compiler used to link trusted WASI runners has these imports.
// Descriptors never cross the component resource boundary.
extern fn native_preopen(path: const u8[:]) -> i64 = "wt_preopen";
extern fn native_open(path: const u8[:], fd: i64, flags: i64) -> i64 = "wt_open";
extern fn native_mutate(path: const u8[:], dest: const u8[:], fd: i64, other: i64, op: i64) -> i64 = "wt_mutate";
extern fn native_read(buf: u8[:], fd: i64, offset: i64, op: i64) -> i64 = "wt_read";
extern fn native_write(buf: const u8[:], fd: i64, offset: i64, op: i64) -> i64 = "wt_write";
extern fn native_ctl(fd: i64, op: i64, arg: i64) -> i64 = "wt_ctl";
