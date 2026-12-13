import std;
import os;
import types.error;
import types.features;
import decode.reader;
import decode.decoder;
import decode.module;

// Ports of wtime-decode's t008 dispatch and t024 external module audits.
// Keep the decoder isolated from validation, which needs a complete body.
fn check_instruction(data: const u8[:], expected: bool) -> bool {
    var m = wdec::Module {};
    var r = wdec::reader_new(data, wtype::features_all_phase3_core());
    var depth: i64 = 1;
    let _, err = wdec::decode_one_insn(r, m, depth, 10000000);
    return wtype::err_is_ok(err) == expected;
}

fn check_module(path: const u8[:]) -> bool {
    var data: u8[>..] = [];
    if !read_file(path, data) { return false; }
    var m = wdec::Module {};
    let cfg = wtype::config_all_phase3();
    let err = wdec::decode_module(data, cfg.features, cfg.limits, m);
    return wtype::err_is_ok(err);
}

fn main() {
    let argv = args();
    var cases: u8[>..] = [];
    if argv.len < 3 || !read_file(argv[1], cases) || cases.len == 0 { exit(2); }
    var pos: i64 = 0;
    var index: i64 = 0;
    var failed = false;
    while pos < cases.len {
        if pos + 2 > cases.len { exit(2); }
        let end = pos + 2 + cases[pos + 1];
        if end > cases.len { exit(2); }
        if !check_instruction(cases[pos + 2..end], cases[pos] == 1) {
            print("opcode mismatch ", index);
            failed = true;
        }
        pos = end;
        index += 1;
    }
    for i in 2..argv.len {
        if !check_module(argv[i]) {
            print("failed to decode ", argv[i]);
            failed = true;
        }
    }
    if failed { exit(1); }
}
