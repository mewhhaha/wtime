// Temporary Linux x64 build tool. Only the embedding library is linked
// with C pointer operations. This tool is never installed.
import std;
import os;
import types.features;
import types.types;
import types.error;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.x64_codegen;
import aot.pgo;
import aot.x64_asm;
import c_api.x64;

let PROCESS = embed_file("process.wasm");
let NUMBERS = embed_file("numbers.wasm");

fn check(err: wtype::Error) {
    if !wtype::err_is_ok(err) {
        var msg: u8[>..] = [];
        wtype::format_error(msg,err);
        write_stderr(msg);
        exit(1);
    }
}

fn main() {
    let argv = args();
    var raw: u8[>..] = [];
    if argv.len != 3 || !read_file(argv[1],raw) { exit(1); }
    var m = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    check(wdec::decode_module(raw,features,limits,m));
    if m.has_start { exit(1); }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(m,ex.name) == "_start" {
            m.has_start = true;
            m.start_func = ex.index;
        }
    }
    if !m.has_start { exit(1); }
    check(wval::validate_module(m,features,limits));
    var pgo = waot::Pgo {};
    if !waot::pgo_prepare(pgo,m,raw,"") { exit(1); }
    var out: u8[>..] = [];
    var tick = waot::X64Asm {};
    waot::epoch_entry(tick);
    check(waot::compile_x64_with_linker(m,true,true,NUMBERS,PROCESS,&pgo,out,
        "wtime_engine_increment_epoch",tick.code,false,waot::c_binding));
    if !write_file_atomic(argv[2],out) { exit(1); }
}
