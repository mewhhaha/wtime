import goose_host.accelerate;
import std;
import decode.module;
import os;
import types.error;
import types.features;
import types.types;
import types.parallel;
import runtime.store;
import runtime.exec;
import runtime.backtrace;
import wasi.preview1;
import goose_host.host;

let USAGE = "usage: wtime-goose [--tier decoded|compact|register|register-adaptive=N] [--timing-json path] module.wasm [-- program arguments]\n";

fn usage_error(msg: const u8[:], arg: const u8[:] = "") {
    write_stderr(USAGE);
    write_stderr("wtime-goose: error: ");
    write_stderr(msg);
    write_stderr(arg);
    write_stderr("\n");
    exit(2);
}

fn host_error(msg: const u8[:]) {
    write_stderr("wtime Goose host: ");
    write_stderr(msg);
    write_stderr("\n");
    exit(1);
}

fn path_error(path: const u8[:]) {
    var msg: u8[>..] = [];
    format(msg, path, ": ");
    if is_dir(path) { msg.append("Is a directory (os error 21)"); }
    else if file_exists(path) { msg.append("Permission denied (os error 13)"); }
    else { msg.append("No such file or directory (os error 2)"); }
    host_error(msg);
}

fn adaptive_tier(arg: const u8[:]) -> bool {
    let prefix = "register-adaptive=";
    if arg.len <= prefix.len || arg[..prefix.len] != prefix { return false; }
    var start = prefix.len;
    if arg[start] == '+' { start += 1; }
    var n: u64 = 0;
    for b in arg[start..] {
        if b < '0' || b > '9' || n > (0xffffffffffffffff - ((b - '0') as u64)) / 10 { return false; }
        n = n * 10 + (b - '0');
    }
    return start < arg.len;
}

struct Phases {
    compiled: i64 = 0,
    ready: i64 = 0,
}

fn run_module(eng: wrt::Engine&, store: wrt::Store&, host: wgoose::Host&, raw: const u8[:], phases: Phases&, msg: u8[>..]&) {
    var native_img = wgoose::NativeImage {};
    let mod_id, ec, native = wgoose::compile_guest(eng, raw, native_img);
    if !wtype::err_is_ok(ec) { wtype::format_error(msg, ec); return; }
    phases.compiled = clock_ns();
    let hosts = wgoose::goose_bind_module_imports(eng, mod_id, store, host);
    if hosts.kind == wtype::ErrorKind.Host { msg.append(hosts.msg); return; }
    if !wtype::err_is_ok(hosts) { wtype::format_error(msg, hosts); return; }
    if native && wgoose::run_native(eng, store, host, raw, native_img, phases.compiled, phases.ready) { return; }
    let inst_id, ei = wrt::instantiate_module_with_host(eng, store, mod_id) { hk, hid =>
        wgoose::goose_dispatch(eng, store, host, hid)
    };
    if host.failure.len != 0 { msg.append(host.failure); return; }
    if !wtype::err_is_ok(ei) { wtype::format_error(msg, ei); return; }
    let _ = wwasi::wasi_attach_instance(store, inst_id);
    let reserve, has_reserve = wrt::store_instance_export(store, inst_id, "goose.reserve");
    if has_reserve && reserve.kind == wtype::ExternalKind.Func { host.reserve = reserve.addr; }
    let _, emscripten = wrt::store_instance_export(store, inst_id, "__set_stack_limits");
    if emscripten { msg.append("emscripten standalone modules are not supported by this host"); return; }
    let ext, found = wrt::store_instance_export(store, inst_id, "_start");
    if !found { msg.append("module does not export _start"); return; }
    if ext.kind != wtype::ExternalKind.Func { msg.append("'_start' is not a function"); return; }
    phases.ready = clock_ns();
    var no_args: wtype::Value[>..] = [];
    let out = wrt::invoke_func_with_host(eng, store, ext.addr, no_args) { hk, hid =>
        wgoose::goose_dispatch(eng, store, host, hid)
    };
    if store.wasi_exited { return; }
    if host.failure.len != 0 { msg.append(host.failure); return; }
    match out.kind {
        Returned => {},
        Error => {
            wtype::format_error(msg, out.err);
            if out.err.kind == wtype::ErrorKind.Trap { wrt::format_backtrace(eng, store, msg); }
        },
        Exception => {
            msg.append("uncaught guest exception: ExceptionRef(");
            wtype::format_handle(msg, out.exception.owner, out.exception.idx, out.exception.gen);
            msg.push(')');
        },
        Suspended => {
            msg.append("guest suspended at Tag(");
            wtype::format_handle(msg, out.tag.store, out.tag.addr, 0);
            msg.push(')');
        },
        Paused => { msg.append("unexpected worker pause outside the scheduler"); },
    }
}

fn main() {
    if wtype::dispatch_blob_worker(wgoose::compile_worker) { return; }
    let argv = args();
    var end = argv.len;
    for i in 1..argv.len { if argv[i] == "--" { end = i; break; } }
    var module: i64 = -1;
    var timing: i64 = -1;
    var tier: i64 = -1;
    var idx: i64 = 1;
    while idx < end {
        let a = argv[idx];
        idx += 1;
        if a == "-h" || a == "--help" { write_stdout(USAGE); exit(0); }
        if a == "--timing-json" {
            if idx >= end { usage_error("--timing-json needs a path"); }
            timing = idx;
            idx += 1;
        } else if a == "--tier" {
            if idx >= end { usage_error("--tier needs a value"); }
            let t = argv[idx];
            if t != "decoded" && t != "compact" && t != "register" && t != "register-eager" && !adaptive_tier(t) {
                usage_error("unknown tier ", t);
            }
            tier = idx;
            idx += 1;
        } else if module >= 0 || (a.len != 0 && a[0] == '-') {
            usage_error("unrecognized argument ", a);
        } else { module = idx - 1; }
    }
    if module < 0 { usage_error("the following arguments are required: module"); }
    var raw: u8[>..] = [];
    if !read_file(argv[module], raw) { path_error(argv[module]); }
    // The Rust default build exposes the tier syntax but only enables decoded.
    if tier >= 0 && argv[tier] != "decoded" {
        if argv[tier] == "compact" { host_error("DisabledFeature: unavailable execution policy: Compact"); }
        if adaptive_tier(argv[tier]) { host_error("this build has no register executor"); }
        host_error("DisabledFeature: unavailable execution policy: Register");
    }
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_call_depth = 4000000;
    cfg.limits.max_stack_height = 64000000;
    cfg.limits.max_memory_pages = 1048576;
    cfg.limits.max_memory_bytes = 68719476736;
    cfg.limits.max_store_memory_bytes = 68719476736;
    cfg.limits.max_instructions = 1073741824;
    cfg.limits.max_module_bytes = 268435456;
    var module_pool = wdec::Module {};
    var eng = wrt::Engine { pool: module_pool, .. };
    let init = wrt::engine_init(eng, cfg);
    if !wtype::err_is_ok(init) { host_error(init.msg); }
    var store = wrt::Store {};
    wrt::store_init(store, eng);
    if end == argv.len { wwasi::wasi_add_arg(store, "program"); }
    else {
        wwasi::wasi_add_arg(store, argv[module]);
        for i in end + 1..argv.len { wwasi::wasi_add_arg(store, argv[i]); }
    }
    var msg: u8[>..] = [];
    var host = wgoose::Host {};
    read_stdin(host.input);
    host.origin = clock_ns();
    let start = clock_ns();
    var phases = Phases { compiled: start, ready: start };
    run_module(eng, store, host, raw, phases, msg);
    let finish = clock_ns();
    var memory_flag: u8[>..] = [];
    if store.wasi_memory >= 0 && env("WTIME_GOOSE_MEMORY", memory_flag) {
        format(host.stderr, "wtime memory bytes: ", store.mems[store.wasi_memory].cur_pages * 65536, "\n");
    }
    if !store.wasi_exited { host.stderr.append(msg); }
    if host.stderr.len != 0 {
        var text: u8[>..] = [];
        each_utf8(host.stderr) { cp => push_utf8(text, cp); };
        text.push(10);
        write_stderr(text);
    }
    if timing >= 0 {
        var report: u8[>..] = [];
        format(report, "{\n  \"engine\": \"wtime\",\n  \"tier\": \"decoded\",\n  \"compile_instantiate_ns\": ",
            phases.ready - start, ",\n  \"compile_ns\": ", phases.compiled - start,
            ",\n  \"start_function_ns\": ", finish - phases.ready, ",\n  \"engine_total_ns\": ", finish - start, "\n}\n");
        if !write_file(argv[timing], report) { path_error(argv[timing]); }
    }
    if store.wasi_exited { exit(store.wasi_exit_code); }
    exit(if msg.len != 0 { 1 } else { 0 });
}
