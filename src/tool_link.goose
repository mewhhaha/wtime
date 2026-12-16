// Cross-link the private x64 tool from the bootstrap Wasm.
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
import tool_platform;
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
    check(wval::validate_for_codegen(m,features,limits));
    var host = waot::X64Asm {};
    var imports = waot::ToolImports {};
    waot::tool_prefix(host,imports);
    var image: u8[>..] = [];
    check(waot::compile_x64_with_linker(m,false,false,NUMBERS,PROCESS,null,image,
        "","",false,false,false,null,[],2,null,false,host.code) {
        asm, module, imp, trap, init, functions => -1 as i64
    });
    var out: u8[>..] = [];
    if !waot::tool_image(imports,image,out) || !write_file_atomic(argv[2],out) { exit(1); }
}
