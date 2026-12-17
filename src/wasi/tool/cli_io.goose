namespace wwasi;

import os;
import wasi.tool_files;

extern fn cli_input(path: const u8[:], limit: i64, out: u8[>..]&) -> i64 = "wt_cli_input";

fn cli_write(data: const u8[:]) -> i64 {
    write_stdout(data);
    return 0;
}

fn command_output(path: const u8[:], data: const u8[:]) -> i64 {
    return if wpath::replace_file(path,data) { 0 } else { -1 };
}
