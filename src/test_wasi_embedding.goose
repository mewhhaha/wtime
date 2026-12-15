// Native Linux equivalent of the wtime-wasi-host library example.
// The caller owns the output buffers. A guest may exit with any code,
// including 1, so check the error buffer independently of the status.
import std;
import os;
import wasi.store_machine;
import aot.serialized;
import aot.store_compile;
import aot.store_incremental;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.budget;
import wasi.preview1;
import wasi.preview1_files;
import wasi.store_host;
import wasi.command_threads;

fn run(bytes: const u8[:], directory: const u8[:], out: u8[>..]&, error: u8[>..]&) -> i32 {
    var image: u8[>..] = [];
    var session = waot::StoreSession {};
    let result = waot::try_store_compile(session,bytes,waot::StoreProfile {},image,error,false,[],[],"");
    if result != waot::CompileOutcome.Compiled {
        if error.len == 0 { error.append("unsupported native module"); }
        return 1;
    }

    var pool = wdec::Module {};
    var engine = wrt::Engine { pool: pool, .. };
    let ready = wrt::engine_init(engine,wtype::config_all_phase3());
    if !wtype::err_is_ok(ready) { error.append(ready.msg); return 1; }
    var store = wrt::Store {};
    wrt::store_init(store,engine);
    let hosts = wwasi::wasi_register_imports(engine,store);
    if !wtype::err_is_ok(hosts) { error.append(hosts.msg); return 1; }

    store.host_capture_stdio = true;
    wwasi::wasi_stdin_bytes(store,"");
    wwasi::wasi_add_arg(store,"demo");
    wwasi::wasi_add_arg(store,"--flag");
    wwasi::wasi_add_env(store,"MODE","sandbox");
    var files = wwasi::Preview1Files {};
    if !wwasi::p1_mount(files,directory,"/work",false) {
        error.append("cannot preopen the work directory");
        return 1;
    }
    let lane = wwasi::CommandLane { preview1_only: true, .. };
    let code = wwasi::run_core_image(engine,lane,image,files,store,wrt::ExecutionLimits {},error);
    wwasi::p1_close_all(files);
    out.append(store.host_stdout);
    return code;
}

fn main() {
    let argv = args();
    var bytes: u8[>..] = [];
    if argv.len != 3 || !read_file(argv[1],bytes) { exit(2); }
    var out: u8[>..] = [];
    var error: u8[>..] = [];
    let code = run(bytes,argv[2],out,error);
    if error.len != 0 { write_stderr(error); exit(1); }
    write_stdout(out);
    exit(code);
}
