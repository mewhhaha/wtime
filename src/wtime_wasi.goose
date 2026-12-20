import std;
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
    if argv.len < 2 || argv[1] == "--help" || argv[1] == "-h" {
        write_stdout("usage: wtime-wasi [--dir HOST[::GUEST]] [--ro-dir HOST[::GUEST]] module.wasm [-- args...]\n");
        exit(0);
    }

    var files = wwasi::Preview1Files { standalone: true, .. };
    var mod_path: u8[>..] = [];
    var preopens: i64[>..] = [];
    var arg_indices: i64[>..] = [];
    var idx: i64 = 1;
    var after_sep = false;
    while idx < argv.len {
        let a = argv[idx];
        if !after_sep && a == "--" {
            after_sep = true;
            idx += 1;
            continue;
        }
        let readonly = a == "--ro-dir" || (a.len >= 9 && a[..9] == "--ro-dir=");
        if !after_sep && (a == "--dir" || (a.len >= 6 && a[..6] == "--dir=") || readonly) {
            var start: i64 = 0;
            if a == "--dir" || a == "--ro-dir" {
                idx += 1;
                if idx >= argv.len { write_stderr("wtime-wasi: missing mount path\n"); exit(1); }
            } else { start = if readonly { 9 } else { 6 }; }
            let spec = argv[idx][start..];
            var split = spec.len;
            var at: i64 = 0;
            for k in spec.len {
                if spec[k] == ':' && k+1 < spec.len && spec[k+1] == ':' {
                    split = k;
                    at = k+2;
                    break;
                }
            }
            let dir = spec[..split];
            let guest = spec[at..];
            if dir.len == 0 || guest.len == 0 { write_stderr("wtime-wasi: empty mount path\n"); exit(1); }
            let fd = wwasi::native_preopen(dir);
            if fd == -38 {
                preopens.push(idx);
                preopens.push(at + start);
            } else if !wwasi::p1_preopen(files, fd, guest, !readonly) {
                write_stderr("wtime-wasi: failed to preopen directory\n");
                exit(1);
            }
            idx += 1;
            continue;
        }
        if mod_path.len == 0 && !after_sep {
            mod_path.append(a);
            arg_indices.push(idx);
        } else {
            arg_indices.push(idx);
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
    var p: i64 = 0;
    while p < preopens.len {
        wwasi::wasi_add_preopen(store, argv[preopens[p]][preopens[p+1]..]);
        p += 2;
    }
    for ai in arg_indices { wwasi::wasi_add_arg(store, argv[ai]); }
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
