namespace wwasi;

import wasi.store_api;

extern fn native_preopen(path: const u8[:]) -> i64 = "wt_preopen";
extern fn native_open(path: const u8[:], fd: i64, flags: i64) -> i64 = "wt_open";
extern fn native_mutate(path: const u8[:], dest: const u8[:], fd: i64, other: i64, op: i64) -> i64 = "wt_mutate";
extern fn native_read(buf: u8[:], fd: i64, offset: i64, op: i64) -> i64 = "wt_read";
extern fn native_write(buf: const u8[:], fd: i64, offset: i64, op: i64) -> i64 = "wt_write";
extern fn native_ctl(fd: i64, op: i64, arg: i64) -> i64 = "wt_ctl";

fn native_readlink(parent: i64, path: const u8[:], fd: i64, out: u8[:]) -> i64 {
    return native_read(out,fd,0,2);
}
