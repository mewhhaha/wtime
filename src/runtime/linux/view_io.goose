namespace wrt;

extern fn view_io(op: i64, base: i64, n: i64, arg: i64) -> i64 = "wt_view";
extern fn view_atomic(base: i64, offset: u64, width: u64, kind: u32, arg: u64, replacement: u64) -> u64 = "wt_view_atomic";
extern fn view_spawn(job: i64, lane: i64, first: i64, second: i64) -> i64 = "wt_view_spawn";
extern fn view_join(control: i64) -> i64 = "wt_view_join";
extern fn view_wait(base: i64, offset: u64, width: u64, expected: u64, timeout: i64) -> i64 = "wt_view_wait";
extern fn view_group_wait(base: i64, offset: u64, width: u64, expected: u64, timeout: i64, stop: i64) -> i64 = "wt_view_group_wait";
