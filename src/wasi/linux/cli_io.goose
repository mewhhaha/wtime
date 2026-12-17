namespace wwasi;

import wasi.native;

extern fn cli_input(path: const u8[:], limit: i64, out: u8[>..]&) -> i64 = "wt_cli_input";

fn cli_write(data: const u8[:]) -> i64 {
    var pos: i64 = 0;
    while pos < data.len {
        let n = native_write(data[pos..],1,0,1);
        if n == -4 { continue; }
        if n <= 0 { return if n < 0 { n } else { -5 }; }
        pos += n;
    }
    return 0;
}

extern fn command_output(path: const u8[:], data: const u8[:]) -> i64 = "wt_command_output";
