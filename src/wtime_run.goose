import std;
import aot.serialized;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import runtime.store;
import runtime.budget;
import runtime.backtrace;
import runtime.exec;
import wasi.preview1;
import wasi.threads;
import wasi.store_host;
import wasi.preview1_files;
import wasi.command;
import wasi.http_server;
import wasi.http_workers;
import wasi.native;
import wasi.context;
import wasi.filesystem;
import component.error;
import component.wit;
import component.binary;
import component.compile;

fn main() {
    let argv = args();
    if argv.len < 2 || argv[1] == "--help" || argv[1] == "-h" {
        write_stdout(usage());
        exit(0);
    }
    let cmd = argv[1];
    if cmd == "compile" { compile_command(argv); return; }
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
    if cmd == "--max-threads" || starts_with(cmd,"--max-threads=") || cmd == "--allow-precompiled" || cmd == "--spectre" || fuel_option(cmd) || epoch_option(cmd) || cmd == "--allow-net" || cmd == "--allow-loopback" || mount_option(cmd) || cmd == "run" || cmd == "--env" || starts_with(cmd, "--env=") || (cmd.len > 0 && cmd[0] != '-') {
        let serve = cmd == "serve";
        var trusted = false;
        var spectre = false;
        var threads = wwasi::ThreadGroup {};
        var explicit_limit = false;
        var options = wwasi::HttpServerConfig {};
        var address: u8[..520] = "127.0.0.1:8080";
        var path: i64 = if cmd == "run" || serve { 2 } else { 1 };
        var store = wrt::Store {};
        var ctx = wwasi::Preview2 { detect_terminals: true, .. };
        while path < argv.len {
            if argv[path] == "--spectre" { spectre = true; path += 1; continue; }
            if argv[path] == "--allow-precompiled" { trusted = true; path += 1; continue; }
            if !serve && (argv[path] == "--max-threads" || starts_with(argv[path],"--max-threads=")) {
                threads.limit = option_number(argv,path,"--max-threads");
                explicit_limit = true;
                continue;
            }
            if fuel_option(argv[path]) {
                options.limits.has_fuel = true;
                options.limits.fuel = option_number(argv,path,"--fuel");
                continue;
            }
            if epoch_option(argv[path]) {
                options.limits.timeout_ns = duration_ns(option_number(argv,path,"--epoch-ms"));
                continue;
            }
            if serve && (argv[path] == "--workers" || starts_with(argv[path],"--workers=")) {
                options.workers = option_number(argv,path,"--workers");
                continue;
            }
            if serve && argv[path] == "--pooling" {
                if options.pooling_max_instances == 0 { options.pooling_max_instances = 1000; }
                path += 1;
                continue;
            }
            if serve && (argv[path] == "--pooling-max-instances" || starts_with(argv[path],"--pooling-max-instances=")) {
                options.pooling_max_instances = option_number(argv,path,"--pooling-max-instances") as u32;
                continue;
            }
            if serve && argv[path] == "--access-log" { options.access_log = true; path += 1; continue; }
            if serve && (argv[path] == "--shutdown-timeout-ms" || starts_with(argv[path],"--shutdown-timeout-ms=")) {
                let ms = option_number(argv,path,"--shutdown-timeout-ms");
                options.shutdown_timeout_ns = duration_ns(ms);
                continue;
            }
            if serve && argv[path] == "--no-http2" { options.enable_http2 = false; path += 1; continue; }
            if serve && (argv[path] == "--addr" || starts_with(argv[path],"--addr=")) {
                var off: i64 = 7;
                if argv[path] == "--addr" { off = 0; path += 1; }
                if path == argv.len || argv[path].len-off > 520 { write_stderr("wtime-run: invalid --addr\n"); exit(1); }
                address.clear();
                address.append(argv[path][off..]);
                path += 1;
                continue;
            }
            if argv[path] == "--allow-net" || argv[path] == "--allow-loopback" {
                ctx.allow_net = argv[path] == "--allow-net";
                ctx.allow_loopback = !ctx.allow_net;
                path += 1;
                continue;
            }
            if mount_option(argv[path]) {
                let opt = argv[path];
                let ro = starts_with(opt, "--ro-dir");
                var skip: i64 = if ro { 9 } else { 6 };
                if opt == "--dir" || opt == "--ro-dir" {
                    path += 1;
                    if path == argv.len { write_stderr("wtime-run: missing directory mount\n"); exit(1); }
                    skip = 0;
                }
                var msg: u8[>..] = [];
                if !wwasi::mount_dir(ctx, argv[path][skip..], ro, msg) {
                    write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n"); exit(1);
                }
                path += 1;
                continue;
            }
            if argv[path] != "--env" && !starts_with(argv[path],"--env=") {
                if serve && starts_with(argv[path],"-") { write_stderr("wtime-run: unsupported serve option\n"); exit(1); }
                break;
            }
            var start: i64 = 6;
            if argv[path] == "--env" {
                path += 1;
                if path == argv.len { write_stderr("wtime-run: missing value for --env\n"); exit(1); }
                start = 0;
            }
            let spec = argv[path][start..];
            var eq: i64 = 0;
            while eq < spec.len && spec[eq] != '=' { eq += 1; }
            if eq == 0 || eq == spec.len { write_stderr("wtime-run: expected KEY=VALUE for --env\n"); exit(1); }
            wwasi::wasi_add_env(store, spec[..eq], spec[eq+1..]);
            path += 1;
        }
        if argv.len <= path { write_stderr("wtime-run: missing module path\n"); exit(1); }
        var raw: u8[>..] = [];
        if !read_file(argv[path], raw) { write_stderr("wtime-run: failed to read file\n"); exit(1); }
        var kind = waot::detect_precompiled_kind(raw);
        if kind != waot::PrecompiledKind.None {
            check_trust(argv[path],kind,serve,trusted);
        } else if !serve && !wcomp::is_component_binary(raw) && !starts_with(raw,"\x00asm\x01\x00\x00\x00") {
            write_stderr("wtime-run: \x60");
            write_stderr(argv[path]);
            write_stderr("\x60 is not a recognized Core WebAssembly module, Component Model binary, or precompiled \x60.cwasm\x60 artifact\n");
            exit(1);
        }
        if spectre && kind == waot::PrecompiledKind.None {
            // Only execute the image compiled here from validated Wasm.
            // Artifacts supplied by the caller still require explicit trust.
            var generated: u8[>..] = [];
            var error: u8[>..] = [];
            let profile = waot::StoreProfile { spectre: true,fuel: options.limits.has_fuel,
                epoch: options.limits.timeout_ns >= 0, .. };
            if !wcomp::compile_artifact(raw,profile,generated,error) {
                write_stderr("wtime-run: failed to compile module: "); write_stderr(error); write_stderr("\n");
                exit(1);
            }
            raw.clear();
            raw.append(generated);
            kind = waot::detect_precompiled_kind(raw);
            trusted = true;
        }
        if serve {
            options.trusted_bundle = trusted && kind == waot::PrecompiledKind.Component;
            options.spectre = spectre;
            if argv.len != path+1 { write_stderr("wtime-run: unexpected serve argument\n"); exit(1); }
            options.shutdown_fd = wwasi::native_shutdown_fd();
            if options.shutdown_fd < 0 { write_stderr("wtime-run: failed to install shutdown signal handler\n"); exit(1); }
            options.log_shutdown = true;
            let status = wwasi::http_listen(address,argv[path],raw,ctx,store,options);
            wwasi::close_file(options.shutdown_fd);
            wwasi::close_files(ctx);
            exit(status);
        }
        var module_pool = wdec::Module {};
        var eng = wrt::Engine { pool: module_pool, .. };
        let _ = wrt::engine_init(eng, wtype::config_all_phase3());
        wrt::store_init(store, eng);
        wwasi::wasi_add_arg(store, argv[path]);
        var arg = path+1;
        if arg < argv.len && argv[arg] == "--" { arg += 1; }
        for i in arg..argv.len { wwasi::wasi_add_arg(store, argv[i]); }
        let bundle = trusted && kind == waot::PrecompiledKind.Component;
        if bundle || wcomp::is_component_binary(raw) {
            let code, linked, err = wwasi::run_component_command(eng,store,raw,ctx,options.limits,bundle,spectre);
            wwasi::close_files(ctx);
            if err.kind != wcomp::ComponentErrorKind.None {
                var msg: u8[>..] = [];
                if bundle && err.kind == wcomp::ComponentErrorKind.Decode {
                    format(msg,"wtime-run: failed to deserialize precompiled component \x60",argv[path],"\x60: ",err.message,"\n");
                    write_stderr(msg);
                    exit(code);
                }
                format(msg, "wtime-run: ", if linked && ctx.preview3 { "WASI Preview 3 execution failed" } else if linked { "WASI Preview 2 execution failed" } else { "failed to instantiate component" },
                    ": ");
                if err.kind != wcomp::ComponentErrorKind.Runtime { format(msg,wcomp::component_error_name(err.kind),": "); }
                msg.append(err.message);
                wrt::format_backtrace(eng, store, msg);
                msg.push('\n');
                write_stderr(msg);
            }
            exit(code);
        }
        // The module format selects the owner of the pinned mount handles.
        var files = wwasi::Preview1Files {};
        for m in ctx.mounts {
            if !wwasi::p1_preopen(files, m.fd, ctx.mount_names[m.start..m.end], (m.flags & 32) != 0) {
                write_stderr("wtime-run: too many directory mounts\n");
                exit(1);
            }
        }
        ctx.mounts.clear();
        let hosts = wwasi::wasi_register_imports(eng, store);
        if !wtype::err_is_ok(hosts) {
            write_stderr("wtime-run: ");
            write_stderr(hosts.msg);
            write_stderr("\n");
            exit(wtype::cli_exit_code(hosts.kind));
        }
        if kind == waot::PrecompiledKind.CoreModule {
            var error: u8[>..] = [];
            let status = wwasi::run_trusted_core(argv[path],raw,files,store,options.limits,spectre,error);
            wwasi::p1_close_all(files);
            if error.len != 0 { write_stderr("wtime-run: "); write_stderr(error); write_stderr("\n"); }
            exit(status);
        }
        let mod_id, ec = wrt::engine_compile_single(eng, raw);
        if !wtype::err_is_ok(ec) { write_stderr("wtime-run: compile failed\n"); exit(2); }
        wrt::set_execution_limits(store,options.limits);
        let link = wwasi::link_threads(eng,store,threads,explicit_limit);
        if !wtype::err_is_ok(link) { command_error(eng,store,"failed to register wasi:threads imports",link); }
        let err = wwasi::run_threads(eng,store,mod_id,threads,files);
        wwasi::p1_close_all(files);
        if store.wasi_exited { exit(store.wasi_exit_code); }
        if !wtype::err_is_ok(err) {
            if store.scope > 0 {
                var msg: u8[>..] = [];
                format(msg,"wtime-run: WASI thread ",threads.workers[store.scope].tid," trapped: ",err.msg,"\n");
                write_stderr(msg);
                exit(1);
            }
            if !threads.workers[0].started { command_error(eng,store,"failed to instantiate core module",err); }
            command_error(eng,store,"WASI Preview 1 execution failed",err);
        }
        exit(0);
    }
    var msg: u8[>..] = [];
    if cmd == "--cache-dir" && argv.len == 2 { msg.append("missing value for --cache-dir"); }
    else if cmd == "--cache-dir" && starts_with(argv[2],"-") {
        format(msg,"missing value for --cache-dir (got option \x60",argv[2],"\x60; use \x60--cache-dir=",argv[2],"\x60 for a dash-prefixed path)");
    } else { format(msg,"unknown option \x60",cmd,"\x60"); }
    write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n\n"); write_stderr(usage());
    exit(2);
}

fn check_trust(path: const u8[:], kind: waot::PrecompiledKind, serve: bool, trusted: bool) {
    let core = kind == waot::PrecompiledKind.CoreModule;
    if serve && core {
        write_stderr("wtime-run: \x60");
        write_stderr(path);
        write_stderr("\x60 is a precompiled Core WebAssembly module; \x60wtime-run serve\x60 requires a WebAssembly Component Model binary or precompiled component\n");
        exit(1);
    }
    if !trusted {
        var msg: u8[>..] = [];
        format(msg,"wtime-run: \x60",path,"\x60 is a precompiled native ",
            if core { "Core WebAssembly module" } else { "WebAssembly Component" },
            " artifact; ",if serve { "serving" } else { "executing" },
            " precompiled \x60.cwasm\x60 artifacts requires \x60--allow-precompiled\x60 (only pass this flag for artifacts compiled by a trusted \x60wtime-run compile\x60 invocation)\n");
        write_stderr(msg);
        exit(1);
    }
}

fn command_error(eng: const wrt::Engine&, store: const wrt::Store&, label: const u8[:], err: wtype::Error) {
    var msg: u8[>..] = [];
    format(msg,"wtime-run: ",label,": ",err.msg);
    wrt::format_backtrace(eng,store,msg);
    msg.push('\n');
    write_stderr(msg);
    exit(1);
}

fn fuel_option(arg: const u8[:]) -> bool {
    return arg == "--fuel" || starts_with(arg,"--fuel=");
}

fn epoch_option(arg: const u8[:]) -> bool {
    return arg == "--epoch-ms" || starts_with(arg,"--epoch-ms=");
}

fn duration_ns(ms: u64) -> i64 {
    return if ms > 9223372036854 { 9223372036854775807 } else { (ms as i64)*1000000 };
}

fn mount_option(arg: const u8[:]) -> bool {
    return arg == "--dir" || arg == "--ro-dir" || starts_with(arg, "--dir=") || starts_with(arg, "--ro-dir=");
}

fn option_number(argv: u8[:][:], path: i64&, flag: const u8[:]) -> u64 {
    var msg: u8[>..] = [];
    let separated = argv[path] == flag;
    if separated { path += 1; }
    if path == argv.len { format(msg,"missing value for ",flag); }
    else {
        let start = if separated { 0 } else { flag.len+1 };
        let raw = argv[path][start..];
        path += 1;
        if (argv[1] == "serve" || flag == "--max-threads") && flag != "--workers" && raw.len == 0 { format(msg,"empty value for ",flag); }
        else if (argv[1] == "serve" || flag == "--max-threads") && flag != "--workers" && separated && raw[0] == '-' { format(msg,"missing value for ",flag," (got option \x60",raw,"\x60)"); }
        else {
            let n, ok = parse_uint(raw);
            if ok && flag == "--pooling-max-instances" && n == 0 { format(msg,flag," must be >= 1"); }
            else if ok && (flag != "--pooling-max-instances" || n <= 4294967295) { return n; }
            else { format(msg,"invalid integer \x60",raw,"\x60 for ",flag); }
        }
    }
    write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n");
    write_stderr("\n");
    write_stderr(usage());
    exit(2);
    return 0;
}

fn usage() -> const u8[:] {
    return "usage: wtime-run [--max-threads N] [--allow-precompiled] [--spectre] [--fuel N] [--epoch-ms N] [--allow-loopback|--allow-net] [--env K=V] [--dir HOST[::GUEST]] [--ro-dir HOST[::GUEST]] MODULE.wasm|MODULE.cwasm [-- args...]\n       --allow-precompiled executes trusted native code with host privileges\n       wtime-run serve [--allow-precompiled] [--workers N] [--pooling] [--pooling-max-instances N] [--fuel N] [--epoch-ms N] [--addr HOST:PORT] [--access-log] [--shutdown-timeout-ms N] [--no-http2] COMPONENT.wasm|COMPONENT.cwasm\n       wtime-run compile [--fuel] [--spectre] INPUT.wasm -o OUTPUT.cwasm\n       wtime-run inspect FILE.wasm|FILE.wit\n       wtime-run check FILE.wasm|FILE.wit\n       wtime-run run MODULE.wasm [-- args...]\n";
}

fn compile_command(argv: u8[:][:]) {
    var input: i64 = -1;
    var output: i64 = -1;
    var skip: i64 = 0;
    var profile = waot::StoreProfile {};
    var i: i64 = 2;
    var msg: u8[>..] = [];
    while i < argv.len {
        let arg = argv[i];
        if arg == "--help" || arg == "-h" { write_stdout(usage()); return; }
        if arg == "--version" || arg == "-V" { print("wtime-run 0.15.0"); return; }
        if arg == "--spectre" { profile.spectre = true; }
        else if arg == "--fuel" { profile.fuel = true; }
        else if starts_with(arg,"--fuel=") {
            let _, valid = parse_uint(arg[7..]);
            if arg.len == 7 { msg.append("empty value for --fuel"); break; }
            if !valid { format(msg,"invalid integer \x60",arg[7..],"\x60 for --fuel"); break; }
            profile.fuel = true;
        } else if arg == "-o" || arg == "--output" {
            i += 1;
            if i == argv.len { format(msg,"missing value for ",arg); break; }
            if starts_with(argv[i],"-") {
                format(msg,"missing value for ",arg," (got option \x60",argv[i],"\x60; use \x60",arg,"=",argv[i],"\x60 for a dash-prefixed path)");
                break;
            }
            output = i;
            skip = 0;
        } else if starts_with(arg,"-o=") || starts_with(arg,"--output=") {
            output = i;
            skip = if arg[1] == 'o' { 3 } else { 9 };
            if skip == arg.len { format(msg,"empty value for ",arg[..skip-1]); break; }
        } else if starts_with(arg,"-") { format(msg,"unknown compile option \x60",arg,"\x60"); break; }
        else if input >= 0 { format(msg,"unexpected extra argument \x60",arg,"\x60 for compile"); break; }
        else { input = i; }
        i += 1;
    }
    if msg.len == 0 && input < 0 { msg.append("missing <input.wasm> argument for compile"); }
    if msg.len == 0 && output < 0 { msg.append("missing required \x60-o <output.cwasm>\x60 option for compile"); }
    if msg.len > 0 {
        write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n\n"); write_stderr(usage());
        exit(2);
    }
    let path = argv[input];
    let dest = argv[output][skip..];
    var raw: u8[>..] = [];
    if !read_file(path,raw) {
        format(msg,"failed to read \x60",path,"\x60");
    } else {
        let kind = waot::detect_precompiled_kind(raw);
        if kind != waot::PrecompiledKind.None {
            format(msg,"\x60",path,"\x60 is already a precompiled ",
                if kind == waot::PrecompiledKind.CoreModule { "Core WebAssembly module" } else { "WebAssembly Component" },
                " artifact; \x60wtime-run compile\x60 expects a Core WebAssembly module or Component Model binary");
        } else if !wcomp::is_component_binary(raw) && !starts_with(raw,"\x00asm\x01\x00\x00\x00") {
            format(msg,"\x60",path,"\x60 is not a recognized Core WebAssembly module or Component Model binary");
        } else {
            var out: u8[>..] = [];
            var error: u8[>..] = [];
            if !wcomp::compile_artifact(raw,profile,out,error) {
                format(msg,"failed to compile \x60",path,"\x60: ",error);
            } else if !write_file_atomic(dest,out) { format(msg,"failed to write \x60",dest,"\x60"); }
        }
    }
    if msg.len > 0 {
        write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n"); exit(1);
    }
}
