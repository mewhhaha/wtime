namespace wtype;

extern fn map_open(input: const u8[:], count: i64, batch: i64) -> i64 = "wt_map_open";
extern fn map_input(out: u8[>..]&, queue: i64) -> i64 = "wt_map_input";
extern fn map_next(data: const u64[:], queue: i64, start: i64) -> i64 = "wt_map_next";
extern fn map_close(out: u64[:], queue: i64) -> i64 = "wt_map_close";
extern fn map_control(op: i64, base: i64, n: i64, arg: i64) -> i64 = "wt_view";
extern fn map_spawn(job: i64, lane: i64, first: i64, second: i64) -> i64 = "wt_view_spawn";
extern fn map_join(control: i64) -> i64 = "wt_view_join";
extern fn map_available() -> i64 = "wt_parallelism";
