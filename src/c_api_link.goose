// Temporary Linux x64 build tool. Only the embedding library is linked
// with C pointer operations. This tool is never installed.
import std;
import os;
import aot.embedding_object;
import aot.embedding_layout;
import tool_platform;
import types.features;
import types.types;
import types.error;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.x64_codegen;
import aot.pgo;
import aot.x64_asm;
import aot.x64_library;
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
    let scalar = argv.len == 4 && argv[3] == "--scalar";
    let tier = argv.len == 4 && argv[3] == "--tier";
    let archive = !scalar && !tier && argv.len == 4;
    var object = waot::EmbeddingObject {};
    if (argv.len != 3 && argv.len != 4) || !read_file(argv[1],raw) { exit(1); }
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
    check(wval::validate_for_codegen(m,features,limits,false,true));
    var pgo = waot::Pgo {};
    if !waot::pgo_prepare(pgo,m,raw,"") { exit(1); }
    var out: u8[>..] = [];
    // Only the public library accepts Engine pointers. The standalone
    // scalar helpers keep their private ABI marker in a separate DSO.
    var host = waot::X64Asm {};
    waot::embedding_x64_prefix(host,object);
    var direct = waot::X64Asm {};
    if scalar { waot::xl_status(direct,8); }
    else if !tier { waot::epoch_entry(direct,object.windows); }
    let symbol = if tier { "" } else if scalar { "wtime_aot_abi_version" } else { "wtime_engine_increment_epoch" };
    check(waot::compile_x64_with_linker(m,true,host.code.len == 0,NUMBERS,PROCESS,&pgo,out,
        symbol,direct.code,false,false,false,null,[],2,null,false,host.code,&object,waot::x64_no_pieces,waot::c_binding));
    if !write_file_atomic(argv[2],out) { exit(1); }
    if archive {
        var assembly: u8[>..] = [];
        waot::embedding_asm(object,out,assembly);
        if !write_file_atomic(argv[3],assembly) { exit(1); }
    }
}
