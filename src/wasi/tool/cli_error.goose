namespace wwasi;

import std;

extern fn system_message(code: i64, out: u8[>..]&) = "wt_cli_message";

fn cli_os_error(msg: u8[>..]&, rc: i64) {
    // Keep host error codes disjoint from the bounded reader's sentinel.
    let code = if rc <= -1000 { -1000-rc } else { 1 };
    system_message(code,msg);
    format(msg," (os error ",code,")");
}
