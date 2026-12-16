namespace wwasi;

import os;

extern fn cli_input(path: const u8[:], limit: i64, out: u8[>..]&) -> i64 = "wt_cli_input";

fn cli_write(data: const u8[:]) -> i64 {
    write_stdout(data);
    return 0;
}
