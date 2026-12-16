import std;
import wasi.mount_policy;
import decode.module;
import os;
import types.error;
import types.features;
import types.types;
import runtime.store;
import runtime.exec;
import wasi.preview1;
import wasi.preview1_files;
import wasi.native;

fn main() {
    let argv = args();
    if argv.len < 2 {
        if wwasi::ALLOW_MOUNTS {
            write_stdout("usage: wtime-wasi [--dir DIR] module.wasm [-- args...]\n");
        } else {
            write_stdout("usage: wtime-wasi module.wasm [-- args...]\n");
        }
        exit(0);
    }

    var module_pool = wdec::Module {};
    var eng = wrt::Engine { pool: module_pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var store = wrt::Store {};
    wrt::store_init(store, eng);
    let hosts = wwasi::wasi_register_imports(eng, store);
    if !wtype::err_is_ok(hosts) {
        write_stderr("wtime-wasi: ");
        write_stderr(hosts.msg);
        write_stderr("\n");
        exit(wtype::cli_exit_code(hosts.kind));
    }

    var files = wwasi::Preview1Files { standalone: true, .. };
    var mod_path: u8[>..] = [];
    var idx: i64 = 1;
    var after_sep = false;
    while idx < argv.len {
        let a = argv[idx];
        if !after_sep && a == "--" {
            after_sep = true;
            idx += 1;
            continue;
        }
        if !after_sep && a == "--dir" && idx + 1 < argv.len {
            let dir = argv[idx+1];
            if !wwasi::ALLOW_MOUNTS {
                write_stderr("wtime-wasi: directory mounts are unavailable in this build\n");
                exit(1);
            }
            let fd = wwasi::native_preopen(dir);
            if fd == -38 { wwasi::wasi_add_preopen(store, dir); }
            else if !wwasi::p1_preopen(files, fd, dir, true) {
                write_stderr("wtime-wasi: failed to preopen directory\n");
                exit(1);
            }
            idx += 2;
            continue;
        }
        if mod_path.len == 0 && !after_sep {
            mod_path.append(a);
            wwasi::wasi_add_arg(store, a);
        } else {
            wwasi::wasi_add_arg(store, a);
        }
        idx += 1;
    }

    if mod_path.len == 0 {
        write_stderr("wtime-wasi: missing module path\n");
        exit(1);
    }
    var raw: u8[>..] = [];
    if !read_file(mod_path, raw) {
        var msg: u8[>..] = [];
        format(msg, "wtime-wasi: failed to read ", mod_path, "\n");
        write_stderr(msg);
        exit(1);
    }
    let mod_id, ec = wrt::engine_compile_single(eng, raw);
    if !wtype::err_is_ok(ec) {
        var msg: u8[>..] = [];
        msg.append("wtime-wasi: ");
        wtype::format_error(msg, ec);
        msg.push('\n');
        write_stderr(msg);
        exit(wtype::cli_exit_code(ec.kind));
    }
    let inst_id, ei = wrt::instantiate_module_with_host(eng, store, mod_id) { hk, hid =>
        wwasi::wasi_dispatch_files(files, store, hk, hid)
    };
    if !wtype::err_is_ok(ei) {
        var msg: u8[>..] = [];
        msg.append("wtime-wasi: ");
        wtype::format_error(msg, ei);
        msg.push('\n');
        write_stderr(msg);
        exit(wtype::cli_exit_code(ei.kind));
    }
    let _ = wwasi::wasi_attach_instance(store, inst_id);
    let ext, found = wrt::store_instance_export(store, inst_id, "_start");
    if !found || ext.kind != wtype::ExternalKind.Func {
        write_stderr("wtime-wasi: module does not export _start\n");
        exit(1);
    }
    var no_args: wtype::Value[>..] = [];
    let out = wrt::invoke_func_with_host(eng, store, ext.addr, no_args) { hk, hid =>
        wwasi::wasi_dispatch_files(files, store, hk, hid)
    };
    wwasi::p1_close_all(files);
    if store.wasi_exited {
        exit(store.wasi_exit_code);
    }
    if out.kind == wrt::OutcomeKind.Error {
        var msg: u8[>..] = [];
        msg.append("wtime-wasi: ");
        wtype::format_error(msg, out.err);
        msg.push('\n');
        write_stderr(msg);
        exit(wtype::cli_exit_code(out.err.kind));
    }
    exit(0);
}
