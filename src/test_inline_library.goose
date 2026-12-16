import std;
import os;
import binary;
import types.error;
import types.features;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.serialized;
import aot.store_inline;

fn main() {
    let argv = args();
    if argv.len != 4 { exit(2); }
    var raw: u8[>..] = [];
    var data: u8[>..] = [];
    if !read_file(argv[1],raw) || !read_file(argv[2],data) { exit(2); }
    var m = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    let ed = wdec::decode_module(raw,features,limits,m);
    if !wtype::err_is_ok(ed) { exit(3); }
    let ev = wval::validate_for_codegen(m,features,limits);
    if !wtype::err_is_ok(ev) { exit(3); }
    var inlines: waot::CrossModuleInline[>..] = [];
    var p: i64 = 0;
    while p < data.len {
        if data.len-p < 12 { exit(2); }
        let end = p+12+binary::u32le(data,p+8);
        if end > data.len { exit(2); }
        inlines.push(waot::CrossModuleInline { binary::u32le(data,p),binary::u32le(data,p+4),data[p+12..end] });
        p = end;
    }
    var out: u8[>..] = [];
    var error: u8[>..] = [];
    if !waot::compile_x64_inline_library(m,inlines,out,error,inlines.len == 0) {
        write_stderr(error);
        exit(1);
    }
    if !write_file(argv[3],out) { exit(2); }
}
