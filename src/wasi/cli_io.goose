namespace wwasi;

import os;

// The direct bootstrap target only exposes whole-file reads.
fn cli_input(path: const u8[:], limit: i64, out: u8[>..]&) -> i64 {
    let _ = limit;
    if read_file(path,out) { return out.len; }
    if is_dir(path) { return -21; }
    return if !file_exists(path) { -2 } else { -5 };
}

fn cli_write(data: const u8[:]) -> i64 {
    write_stdout(data);
    return 0;
}
