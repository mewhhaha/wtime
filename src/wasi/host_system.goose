namespace wwasi;

import os;

let WINDOWS_PATHS = false;

fn system_time_ns(id: u32, origin: u64) -> u64 {
    if id == 0 { return time_ns() as! u64; }
    return (clock_ns() as! u64) - origin;
}

fn system_resolution_ns(id: u32) -> u64 {
    return if id == 0 { 1000 } else { 1 };
}
