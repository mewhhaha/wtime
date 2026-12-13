import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import runtime.store;
import runtime.backtrace;
import runtime.exec;
import wasi.preview1;
import wasi.preview2;
import component.error;
import component.wit;
import component.binary;

fn main() {
    let argv = args();
    if argv.len < 2 {
        write_stdout("usage: wtime-run inspect FILE.wasm|FILE.wit\n       wtime-run check FILE.wasm|FILE.wit\n       wtime-run run MODULE.wasm [-- args...]\n");
        exit(0);
    }
    let cmd = argv[1];
    if cmd == "check" || cmd == "inspect" {
        if argv.len < 3 {
            write_stderr("wtime-run: missing file path\n");
            exit(1);
        }
        var raw: u8[>..] = [];
        if !read_file(argv[2], raw) {
            write_stderr("wtime-run: failed to read file\n");
            exit(1);
        }
        if ends_with(argv[2], ".wit") {
            var doc = wcomp::WitDoc {};
            let ok, err = wcomp::wit_parse(raw, doc);
            if !ok {
                var msg: u8[>..] = [];
                format(msg, "wtime-run: WIT parse error: ", err, "\n");
                write_stderr(msg);
                exit(2);
            }
            var out: u8[>..] = [];
            if cmd == "check" {
                out.append("valid wit\n");
            } else {
                if doc.has_package {
                    format(out, "package ", wcomp::wit_str(doc, doc.package_name), "\n");
                }
                format(out, "interfaces=", doc.interfaces.len, " worlds=", doc.worlds.len, " types=", doc.typedefs.len, " funcs=", doc.funcs.len, "\n");
            }
            write_stdout(out);
            exit(0);
        }
        if wcomp::is_component_binary(raw) {
            var comp = wcomp::Component {};
            let e = wcomp::decode_and_validate(raw, comp);
            if !wtype::err_is_ok(e) {
                var msg: u8[>..] = [];
                msg.append("wtime-run: ");
                wtype::format_error(msg, e);
                msg.push('\n');
                write_stderr(msg);
                exit(2);
            }
            var out: u8[>..] = [];
            if cmd == "check" {
                out.append("valid component\n");
            } else {
                format(out, "component: sections=", comp.section_count, " core_modules=", comp.core_modules.len,
                    " imports=", comp.import_count, " exports=", comp.export_count, "\n");
            }
            write_stdout(out);
            exit(0);
        }
        // Core Wasm module
        let f = wtype::features_all_phase3_core();
        let lim = wtype::limits_default();
        var m = wdec::Module {};
        let ed = wdec::decode_module(raw, f, lim, m);
        if !wtype::err_is_ok(ed) {
            var msg: u8[>..] = [];
            msg.append("wtime-run: ");
            wtype::format_error(msg, ed);
            msg.push('\n');
            write_stderr(msg);
            exit(2);
        }
        let ev = wval::validate_module(m, f, lim);
        if !wtype::err_is_ok(ev) {
            var msg: u8[>..] = [];
            msg.append("wtime-run: ");
            wtype::format_error(msg, ev);
            msg.push('\n');
            write_stderr(msg);
            exit(2);
        }
        var out: u8[>..] = [];
        if cmd == "check" { out.append("valid core module\n"); }
        else {
            format(out, "core module: funcs=", wdec::mod_total_funcs(m), " imports=", m.imports.len, " exports=", m.exports.len, "\n");
        }
        write_stdout(out);
        exit(0);
    }
    if cmd == "--version" || cmd == "-V" { print("wtime-run 0.15.0"); return; }
    if cmd == "run" || (cmd.len > 0 && cmd[0] != '-') {
        let path: i64 = if cmd == "run" { 2 } else { 1 };
        if argv.len <= path { write_stderr("wtime-run: missing module path\n"); exit(1); }
        var raw: u8[>..] = [];
        if !read_file(argv[path], raw) { write_stderr("wtime-run: failed to read file\n"); exit(1); }
        var module_pool = wdec::Module {};
        var eng = wrt::Engine { pool: module_pool, .. };
        let _ = wrt::engine_init(eng, wtype::config_all_phase3());
        var store = wrt::Store {};
        wrt::store_init(store, eng);
        if wcomp::is_component_binary(raw) {
            let code, linked, err = wwasi::run_preview2(eng, store, raw);
            if err.kind != wcomp::ComponentErrorKind.None {
                var msg: u8[>..] = [];
                format(msg, "wtime-run: ", if linked { "WASI Preview 2 execution failed" } else { "failed to instantiate component" },
                    ": ", wcomp::component_error_name(err.kind), ": ", err.message);
                wrt::format_backtrace(eng, store, msg);
                msg.push('\n');
                write_stderr(msg);
            }
            exit(code);
        }
        let hosts = wwasi::wasi_register_imports(eng, store);
        if !wtype::err_is_ok(hosts) {
            write_stderr("wtime-run: ");
            write_stderr(hosts.msg);
            write_stderr("\n");
            exit(wtype::cli_exit_code(hosts.kind));
        }
        wwasi::wasi_add_arg(store, argv[path]);
        for i in path+1..argv.len {
            if argv[i] != "--" { wwasi::wasi_add_arg(store, argv[i]); }
        }
        let mod_id, ec = wrt::engine_compile_single(eng, raw);
        if !wtype::err_is_ok(ec) { write_stderr("wtime-run: compile failed\n"); exit(2); }
        let inst_id, ei = wrt::instantiate_module_with_host(eng, store, mod_id) { hk, hid => wwasi::wasi_dispatch(store, hk, hid) };
        if !wtype::err_is_ok(ei) { write_stderr("wtime-run: instantiate failed\n"); exit(1); }
        let _ = wwasi::wasi_attach_instance(store, inst_id);
        let ext, found = wrt::store_instance_export(store, inst_id, "_start");
        if found && ext.kind == wtype::ExternalKind.Func {
            var no_args: wtype::Value[>..] = [];
            let out = wrt::invoke_func_with_host(eng, store, ext.addr, no_args) { hk, hid => wwasi::wasi_dispatch(store, hk, hid) };
            if store.wasi_exited { exit(store.wasi_exit_code); }
            if out.kind == wrt::OutcomeKind.Error { exit(wtype::cli_exit_code(out.err.kind)); }
        }
        exit(0);
    }
    write_stderr("wtime-run: unknown command\n");
    exit(1);
}
