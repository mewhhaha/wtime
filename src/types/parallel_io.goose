namespace wtype;

fn map_open(input: const u8[:], count: i64, batch: i64) -> i64 { return -38; }
fn map_input(out: u8[>..]&, queue: i64) -> i64 { return -38; }
fn map_next(data: const u64[:], queue: i64, start: i64) -> i64 { return -38; }
fn map_close(out: u64[:], queue: i64) -> i64 { return -38; }
fn map_control(op: i64, base: i64, n: i64, arg: i64) -> i64 { return -38; }
fn map_spawn(job: i64, lane: i64, first: i64, second: i64) -> i64 { return -38; }
fn map_join(control: i64) -> i64 { return -38; }
fn map_available() -> i64 { return 0; }
fn blob_open(input: const u8[:], count: i64) -> i64 { return -38; }
fn blob_input(out: u8[>..]&, handle: i64) -> i64 { return -38; }
fn blob_put(data: const u8[:], handle: i64, slot: i64) -> i64 { return -38; }
fn blob_take(out: u8[>..]&, handle: i64, slot: i64) -> i64 { return -38; }
fn blob_close(handle: i64) -> i64 { return -38; }
