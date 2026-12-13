import std;
import decode.module;
import os;
import types.error;
import types.features;
import types.types;
import runtime.store;
import runtime.exec;
import wasi.preview1;
import goose_host.host;

fn main() {
    let argv = args();
    if argv.len < 2 {
        write_stdout("usage: wtime-goose [--timing-json PATH] module.wasm [-- program arguments]\n");
        exit(0);
    }

    var timing_path: u8[>..] = [];
    var mod_path: u8[>..] = [];
    var idx: i64 = 1;
    var after_sep = false;

    var module_pool = wdec::Module {};
    var eng = wrt::Engine { pool: module_pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var store = wrt::Store {};
    wrt::store_init(store, eng);

    while idx < argv.len {
        let a = argv[idx];
        if !after_sep && a == "--" {
            after_sep = true;
            idx += 1;
            continue;
        }
        if !after_sep && a == "--timing-json" && idx + 1 < argv.len {
            timing_path.clear();
            timing_path.append(argv[idx + 1]);
            idx += 2;
            continue;
        }
        if !after_sep && mod_path.len == 0 {
            mod_path.append(a);
            wwasi::wasi_add_arg(store, a);
        } else {
            wwasi::wasi_add_arg(store, a);
        }
        idx += 1;
    }

    if mod_path.len == 0 {
        write_stderr("wtime-goose: missing module path\n");
        exit(1);
    }
    var raw: u8[>..] = [];
    if !read_file(mod_path, raw) {
        write_stderr("wtime-goose: failed to read module\n");
        exit(1);
    }

    let t0 = clock_ns();
    let mod_id, ec = wrt::engine_compile_single(eng, raw);
    if !wtype::err_is_ok(ec) {
        var msg: u8[>..] = [];
        msg.append("wtime-goose: ");
        wtype::format_error(msg, ec);
        msg.push('\n');
        write_stderr(msg);
        exit(wtype::cli_exit_code(ec.kind));
    }
    let hosts = wgoose::goose_bind_module_imports(eng, mod_id, store);
    if !wtype::err_is_ok(hosts) {
        write_stderr("wtime-goose: ");
        write_stderr(hosts.msg);
        write_stderr("\n");
        exit(wtype::cli_exit_code(hosts.kind));
    }
    let inst_id, ei = wrt::instantiate_module_with_host(eng, store, mod_id) { hk, hid =>
        wgoose::goose_dispatch(store, hk, hid)
    };
    if !wtype::err_is_ok(ei) {
        var msg: u8[>..] = [];
        msg.append("wtime-goose: ");
        wtype::format_error(msg, ei);
        msg.push('\n');
        write_stderr(msg);
        exit(wtype::cli_exit_code(ei.kind));
    }
    let t1 = clock_ns();

    let _ = wwasi::wasi_attach_instance(store, inst_id);
    let ext, found = wrt::store_instance_export(store, inst_id, "_start");
    if found && ext.kind == wtype::ExternalKind.Func {
        var no_args: wtype::Value[>..] = [];
        let out = wrt::invoke_func_with_host(eng, store, ext.addr, no_args) { hk, hid =>
            wgoose::goose_dispatch(store, hk, hid)
        };
        if out.kind == wrt::OutcomeKind.Error && !store.wasi_exited {
            var msg: u8[>..] = [];
            msg.append("wtime-goose: ");
            wtype::format_error(msg, out.err);
            msg.push('\n');
            write_stderr(msg);
            exit(wtype::cli_exit_code(out.err.kind));
        }
    }
    let t2 = clock_ns();

    if timing_path.len > 0 {
        var tj: u8[>..] = [];
        format(tj, "{\"compile_instantiate_ns\":", t1 - t0, ",\"start_function_ns\":", t2 - t1, "}\n");
        let _ = write_file(timing_path, tj);
    }
    if store.wasi_exited {
        exit(store.wasi_exit_code);
    }
    exit(0);
}
