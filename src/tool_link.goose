// Cross-link the private native tool from the bootstrap Wasm.
import std;
import os;
import types.features;
import types.types;
import types.error;
import decode.module;
import decode.decoder;
import validate.validator;
import tool_backend;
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
    let inherit = argv.len == 4 && argv[3] == "--host-env";
    let tls = (argv.len == 4 || argv.len == 5) && argv[3] == "--system-tls";
    if (!inherit && !tls && argv.len != 3) || !read_file(argv[1],raw) { exit(1); }
    var m = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    check(wdec::decode_module(raw,features,limits,m));
    check(wval::validate_for_codegen(m,features,limits));
    var imports = waot::ToolImports { host_env: inherit, tls: tls, .. };
    if tls && argv.len == 5 { imports.tls_dir.append(argv[4]); }
    for imp in m.imports {
        if wdec::mod_slice(m,imp.name_span) == "wt_tool_call" { imports.platform = true; }
    }
    var image: u8[>..] = [];
    check(waot::tool_compile(m,NUMBERS,PROCESS,imports,image));
    var out: u8[>..] = [];
    if !waot::tool_image(imports,image,out) || !write_file_atomic(argv[2],out) { exit(1); }
}
