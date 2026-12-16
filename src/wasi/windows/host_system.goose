namespace wwasi;

extern fn windows_clock(id: u64) -> u64 = "wt_windows_clock";

let WINDOWS_PATHS = true;

fn system_time_ns(id: u32, origin: u64) -> u64 {
    let _ = origin;
    return windows_clock(id);
}

fn system_resolution_ns(id: u32) -> u64 {
    if id != 1 { return 100; }
    let ns = 1000000000 / windows_clock(4);
    return if ns > 0 { ns } else { 1 };
}
