import std;
// Load the native frame layout before the command hosts. With goosew
// v2026.6-2, loading it after the hosts made --check over 10x slower.
import wasi.store_machine;
import aot.serialized;
import aot.store_compile;
import aot.store_incremental;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import decode.reader;
import validate.validator;
import runtime.store;
import runtime.budget;
import runtime.backtrace;
import runtime.exec;
import wasi.cli_io;
import wasi.cli_error;
import wasi.preview1;
import wasi.threads;
import wasi.store_host;
import runtime.view_io;
import wasi.command_threads;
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
import component.instance;
import component.linker;
import wasi.store_component;
import component.compose;

// The command input can be a component or a bundle of multiple modules.
// Apply individual module limits later, when the format is known.
fn read_command_input(path: const u8[:], data: u8[>..]&, msg: u8[>..]&, plug: bool = false) -> bool {
    let n = wwasi::cli_input(path, 0x7ffffffffffffffe, data);
    if n >= 0 { return true; }
    format(msg, "failed to read ", if plug { "--plug " } else { "" }, "\x60", path, "\x60: ");
    wwasi::cli_os_error(msg, n);
    return false;
}

fn write_command_output(path: const u8[:], data: const u8[:], msg: u8[>..]&) {
    let status = wwasi::command_output(path, data);
    if status == 0 { return; }
    if status < 0 { format(msg, "failed to write \x60", path, "\x60"); return; }
    let stage = status >> 12;
    let action = if stage == 0 { "create temporary output for" }
        else if stage == 1 { "write" } else if stage == 2 { "commit" }
        else { "create exclusive temporary output for" };
    format(msg, "failed to ", action, " \x60", path, "\x60: ");
    wwasi::cli_os_error(msg, -(status & 0xfff));
}

fn main() {
    if wwasi::command_worker() { return; }
    let argv = args();
    if argv.len < 2 { usage_error("missing <module.wasm> argument"); return; }
    if argv[1] == "--help" || argv[1] == "-h" {
        write_stdout(usage());
        exit(0);
    }
    let cmd = argv[1];
    if cmd == "compile" || cmd == "compose" { compile_command(argv); return; }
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
    run_command(argv);
}

// Keep the last server pair and every CA path. Resolve paths only after
// parsing so --help and malformed arguments never open TLS inputs.
struct TlsPath {
    arg: i64 = -1,
    start: i64 = 0,
}

fn read_tls_input(argv: u8[:][:], file: TlsPath, label: const u8[:]) {
    let path = argv[file.arg][file.start..];
    var data: u8[>..] = [];
    let n = wwasi::cli_input(path, 0x7ffffffffffffffe, data);
    if n >= 0 { return; }
    var msg: u8[>..] = [];
    msg.append("wtime-run: ");
    if label != "--tls-ca-cert" { msg.append("failed to load TLS server files: "); }
    format(msg, "failed to read ", label, " \x60", path, "\x60: ");
    wwasi::cli_os_error(msg, n);
    msg.push('\n');
    write_stderr(msg);
    exit(1);
}

// Like the default component host without the optional TLS transport,
// check that the supplied files can be read. No TLS connection is made.
fn read_ca_inputs(argv: u8[:][:], ca: const TlsPath[:]) {
    for file in ca { read_tls_input(argv, file, "--tls-ca-cert"); }
}

struct MountArg {
    arg: i64,
    start: i64,
    host_end: i64,
    guest_start: i64,
    readonly: bool,
}

fn open_mounts(argv: u8[:][:], mounts: const MountArg[:], ctx: wwasi::Preview2&) {
    var msg: u8[>..] = [];
    for m in mounts {
        let spec = argv[m.arg][m.start..];
        if !wwasi::mount_at(ctx,spec[..m.host_end],spec[m.guest_start..],m.readonly,msg) {
            write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n"); exit(1);
        }
    }
}

fn require_utf8(label: const u8[:], value: const u8[:]) {
    if wdec::is_valid_utf8(value) { return; }
    var msg: u8[>..] = [];
    format(msg, "invalid UTF-8 in ", label, ": \x60");
    wdec::append_lossy_utf8(value,msg);
    msg.append("\x60");
    usage_error(msg);
}

fn run_command(argv: u8[:][:]) {
    let cmd = argv[1];
    let serve = cmd == "serve";
    var trusted = false;
    var spectre = false;
    var threads = wwasi::ThreadGroup {};
    var explicit_limit = false;
    var cert = TlsPath {};
    var key = TlsPath {};
    var ca: TlsPath[>..] = [];
    var mounts: MountArg[>..] = [];
    var component: i64 = -1;
    var cache: u8[>..] = [];
    var diagnostic: u8[>..] = [];
    var plugs: Plug[>..] = [];
    var options = wwasi::HttpServerConfig {};
    var address: u8[..520] = "127.0.0.1:8080";
    var path: i64 = if cmd == "run" || serve { 2 } else { 1 };
    var store = wrt::Store { gc_trigger: 8388608, .. };
    var ctx = wwasi::Preview2 { detect_terminals: true, .. };
    while path < argv.len {
        let arg = argv[path];
        if arg == "--help" || arg == "-h" { write_stdout(usage()); return; }
        if arg == "--version" || arg == "-V" { print("wtime-run 0.15.0"); return; }
        if !serve && arg == "--" {
            path += 1;
            if path == argv.len { usage_error("missing <module.wasm> after \x60--\x60"); }
            break;
        }
        let flag = path_flag(arg,serve);
        if flag.len > 0 {
            let value = take_path(argv,path,flag);
            let file = TlsPath { path-1, argv[path-1].len-value.len };
            if flag == "--tls-cert" { cert = file; }
            else if flag == "--tls-key" { key = file; }
            else if flag == "--tls-ca-cert" { ca.push(file); }
            else { cache.clear(); cache.append(value); }
            continue;
        }
        if plug_option(argv[path]) { parse_plug(argv,path,plugs); continue; }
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
            if path == argv.len { usage_error("missing value for --addr"); }
            require_utf8("--addr",argv[path][off..]);
            if argv[path].len-off > 520 { write_stderr("wtime-run: invalid --addr\n"); exit(1); }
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
                if path == argv.len { format(diagnostic,"missing value for ",opt); usage_error(diagnostic); }
                skip = 0;
            }
            let end,start,ok = wwasi::parse_mount(argv[path][skip..], diagnostic);
            if !ok { usage_error(diagnostic); }
            mounts.push(MountArg { path,skip,end,start,ro });
            path += 1;
            continue;
        }
        if argv[path] != "--env" && !starts_with(argv[path],"--env=") {
            if starts_with(argv[path],"-") {
                format(diagnostic,if serve { "unknown serve option \x60" } else { "unknown option \x60" },argv[path],"\x60");
                usage_error(diagnostic);
            }
            if !serve { break; }
            if component >= 0 {
                format(diagnostic,"unexpected extra argument \x60",arg,"\x60 for serve");
                usage_error(diagnostic);
            }
            component = path;
            path += 1;
            continue;
        }
        var start: i64 = 6;
        if argv[path] == "--env" {
            path += 1;
            if path == argv.len { usage_error("missing value for --env"); }
            start = 0;
        }
        let spec = argv[path][start..];
        require_utf8("--env",spec);
        var eq: i64 = 0;
        while eq < spec.len && spec[eq] != '=' { eq += 1; }
        if eq == 0 || eq == spec.len {
            if eq == spec.len { format(diagnostic,"expected KEY=VALUE for --env, got \x60",spec,"\x60"); }
            else { format(diagnostic,"empty variable name in --env \x60",spec,"\x60"); }
            usage_error(diagnostic);
        }
        wwasi::wasi_add_env(store, spec[..eq], spec[eq+1..]);
        path += 1;
    }
    if component >= 0 { path = component; }
    if (cert.arg < 0) != (key.arg < 0) { usage_error("--tls-cert and --tls-key must be provided together"); }
    if argv.len <= path {
        usage_error(if serve { "missing <component.wasm> argument for serve" } else { "missing <module.wasm> argument" });
        return;
    }
    // The server sets up its context before reading the component.
    // A command identifies the input format and checks trust first.
    if serve {
        open_mounts(argv,mounts,ctx);
        read_ca_inputs(argv, ca);
        if cert.arg >= 0 {
            read_tls_input(argv, cert, "TLS certificate");
            read_tls_input(argv, key, "TLS private key");
            write_stderr("wtime-run: HTTPS server TLS termination requires building wtime-component-host with --features tls\n");
            exit(1);
        }
    } else {
        for i in path+1..argv.len { require_utf8("guest argument",argv[i]); }
    }
    var raw: u8[>..] = [];
    var input_error: u8[>..] = [];
    if !read_command_input(argv[path], raw, input_error) {
        write_stderr("wtime-run: "); write_stderr(input_error); write_stderr("\n");
        exit(1);
    }
    var kind = waot::detect_precompiled_kind(raw);
    if kind != waot::PrecompiledKind.None {
        if serve && plugs.len != 0 { reject_precompiled_plug(); }
        check_trust(argv[path],kind,serve,trusted);
    } else if serve && !wcomp::is_component_binary(raw) {
        format(diagnostic,"wtime-run: \x60",argv[path],"\x60 is not a WebAssembly Component Model binary\n");
        write_stderr(diagnostic);
        exit(1);
    } else if !serve && !wcomp::is_component_binary(raw) && !starts_with(raw,"\x00asm\x01\x00\x00\x00") {
        write_stderr("wtime-run: \x60");
        write_stderr(argv[path]);
        write_stderr("\x60 is not a recognized Core WebAssembly module, Component Model binary, or precompiled \x60.cwasm\x60 artifact\n");
        exit(1);
    }
    if !serve { open_mounts(argv,mounts,ctx); }
    if plugs.len > 0 {
        if kind != waot::PrecompiledKind.None { reject_precompiled_plug(); }
        var err: u8[>..] = [];
        if !compose_input(argv,argv[path],plugs,raw,err) {
            write_stderr("wtime-run: "); write_stderr(err); write_stderr("\n"); exit(1);
        }
    }
    if (spectre || cache.len != 0) && kind == waot::PrecompiledKind.None {
        // This path accepts validated source and the selected private
        // compiler cache. Standalone artifacts still require explicit trust.
        var generated: u8[>..] = [];
        var error: u8[>..] = [];
        let profile = waot::StoreProfile { spectre: spectre,fuel: options.limits.has_fuel,
            epoch: options.limits.timeout_ns >= 0, .. };
        if !wcomp::compile_artifact(raw,profile,generated,error,cache,false,options.pooling_max_instances > 0) {
            command_compile_error(argv[path],error);
        }
        raw.clear();
        raw.append(generated);
        kind = waot::detect_precompiled_kind(raw);
        trusted = true;
    }
    if serve {
        options.trusted_bundle = trusted && kind == waot::PrecompiledKind.Component;
        options.spectre = spectre;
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
    if trusted && kind != waot::PrecompiledKind.None && options.limits.timeout_ns >= 0 {
        let word = wwasi::watch_native_store(-1,options.limits.timeout_ns);
        if word <= 0 {
            write_stderr("wtime-run: cannot start native Store deadline watcher\n");
            exit(1);
        }
        options.limits.interrupt_word = word as u64;
    }
    let bundle = trusted && kind == waot::PrecompiledKind.Component;
    if bundle || wcomp::is_component_binary(raw) {
        let code, linked, err = run_component_input(eng,store,raw,ctx,options.limits,bundle,spectre,argv,path,ca);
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
    var generated: u8[>..] = [];
    var mod_id: i64 = -1;
    if kind == waot::PrecompiledKind.None {
        let native = wwasi::native_store_cpu() >= 0;
        let mid,ec,stage = wrt::engine_compile_single_stage(eng,raw,native,options.limits.has_fuel);
        if !wtype::err_is_ok(ec) {
            var diagnostic: u8[>..] = [];
            if native { waot::format_compile_error(diagnostic,ec,stage); }
            else { wtype::format_error(diagnostic,ec); }
            command_compile_error(argv[path],diagnostic);
        }
        mod_id = mid;
        if native && native_command(eng.pool,explicit_limit) {
            var session = waot::StoreSession {};
            var error: u8[>..] = [];
            let profile = waot::StoreProfile { fuel: options.limits.has_fuel,epoch: options.limits.timeout_ns >= 0, .. };
            let result = waot::compile_validated_store(session,eng,raw,profile,generated,error,false,[],[],"");
            if result == waot::CompileOutcome.Failed { command_compile_error(argv[path],error); }
            if result == waot::CompileOutcome.Unsupported { generated.clear(); }
            else if profile.epoch {
                let word = wwasi::watch_native_store(-1,options.limits.timeout_ns);
                if word <= 0 { write_stderr("wtime-run: cannot start native Store deadline watcher\n"); exit(1); }
                options.limits.interrupt_word = word as u64;
            }
        }
    }
    let hosts = wwasi::wasi_register_imports(eng, store);
    if !wtype::err_is_ok(hosts) {
        write_stderr("wtime-run: ");
        write_stderr(hosts.msg);
        write_stderr("\n");
        exit(wtype::cli_exit_code(hosts.kind));
    }
    if kind == waot::PrecompiledKind.CoreModule || generated.len != 0 {
        var error: u8[>..] = [];
        let lane = wwasi::CommandLane { limit: threads.limit,explicit_limit: explicit_limit, .. };
        let status = if generated.len != 0 { wwasi::run_core_image(eng,lane,generated,files,store,options.limits,error) }
            else { wwasi::run_trusted_core(eng,lane,argv[path],raw,files,store,options.limits,spectre,error) };
        wwasi::p1_close_all(files);
        if error.len != 0 { write_stderr("wtime-run: "); write_stderr(error); write_stderr("\n"); }
        exit(status);
    }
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

fn command_compile_error(path: const u8[:], message: const u8[:]) {
    write_stderr("wtime-run: failed to compile \x60");
    write_stderr(path);
    write_stderr("\x60: ");
    write_stderr(message);
    write_stderr("\n");
    exit(1);
}

// Hosts without native workers choose the cooperative scheduler before
// instantiation so a start is never retried.
fn native_command(m: const wdec::Module&, explicit_limit: bool) -> bool {
    let workers = wrt::view_io(15,0,0,0) > 0;
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Memory && workers && imp.mem_type.shared { continue; }
        if imp.kind != wdec::ImportKindTag.Func { return false; }
        if !workers && wdec::mod_slice(m,imp.module_span) == "wasi" && wdec::mod_slice(m,imp.name_span) == "thread-spawn" {
            return false;
        }
    }
    for ex in m.exports {
        if !workers && explicit_limit && wdec::mod_slice(m,ex.name) == "wasi_thread_start" { return false; }
        if ex.kind == wtype::ExternalKind.Func && ex.index < m.imported_funcs && wdec::mod_slice(m,ex.name) == "_start" {
            return false;
        }
    }
    return true;
}

// Source commands can compile directly into a native plan without a
// cache or a serialized bundle. Decide before linking or running any start
// function. Never retry a guest after an observable effect.
fn run_component_input(eng: wrt::Engine&, s: wrt::Store&, raw: const u8[:], ctx: wwasi::Preview2&,
    limits: wrt::ExecutionLimits, bundle: bool, spectre: bool, argv: u8[:][:], path: i64,
    ca: const TlsPath[:]) -> i32, bool, wcomp::ComponentError {
    s.wasi_clock_origin = clock_ns() as! u64;
    var c = wcomp::Component {};
    var host = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: c, host: host, .. };
    if bundle || wwasi::native_store_cpu() < 0 {
        let prepared = wwasi::prepare_command(eng,raw,limits,bundle,spectre,plan);
        if prepared.kind != wcomp::ComponentErrorKind.None { return 1,false,prepared; }
        read_ca_inputs(argv, ca);
        return wwasi::run_planned_command(eng,s,ctx,limits,plan,0);
    }
    let decoded = wcomp::read_component(raw,c,plan.limits);
    if decoded.kind != wcomp::ComponentErrorKind.None { return 1,false,decoded; }
    let profile = waot::StoreProfile { fuel: limits.has_fuel,epoch: limits.timeout_ns >= 0, .. };
    var error: u8[>..] = [];
    var selected = limits;
    let result = wcomp::compile_component_images(c,profile,plan.native_bytes,plan.native_images,error,-1,false);
    if result == waot::CompileOutcome.Failed { command_compile_error(argv[path],error); }
    if result == waot::CompileOutcome.Compiled {
        wwasi::finish_native_plan(eng,plan);
        if profile.epoch {
            let word = wwasi::watch_native_store(-1,limits.timeout_ns);
            if word <= 0 {
                return 1,false,wcomp::component_error(wcomp::ComponentErrorKind.Runtime,"cannot start native Store deadline watcher");
            }
            selected.interrupt_word = word as u64;
        }
    } else {
        // The native compiler may decline a valid core module. All
        // modules in the component must use the same execution engine.
        plan.engine_id = eng.engine_id;
        let fallback = wcomp::compile_decoded_modules(eng,plan);
        if fallback.kind != wcomp::ComponentErrorKind.None { return 1,false,fallback; }
    }
    read_ca_inputs(argv, ca);
    return wwasi::run_planned_command(eng,s,ctx,selected,plan,0);
}

fn usage_error(msg: const u8[:]) {
    write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n\n"); write_stderr(usage());
    exit(2);
}

fn path_flag(arg: const u8[:], serve: bool) -> const u8[:] {
    if arg == "--cache-dir" || starts_with(arg,"--cache-dir=") { return "--cache-dir"; }
    if arg == "--tls-ca-cert" || starts_with(arg,"--tls-ca-cert=") { return "--tls-ca-cert"; }
    if serve && (arg == "--tls-cert" || starts_with(arg,"--tls-cert=")) { return "--tls-cert"; }
    if serve && (arg == "--tls-key" || starts_with(arg,"--tls-key=")) { return "--tls-key"; }
    return "";
}

// A separate value beginning with '-' is another option. The inline
// form still permits ordinary paths starting with a dash.
fn take_path(argv: u8[:][:], i: i64&, flag: const u8[:]) -> const u8[:] {
    let separate = argv[i] == flag;
    if separate { i += 1; }
    var msg: u8[>..] = [];
    if i == argv.len { format(msg,"missing value for ",flag); }
    else {
        let start = if separate { 0 } else { flag.len+1 };
        let value = argv[i][start..];
        i += 1;
        if value.len == 0 { format(msg,"empty value for ",flag); }
        else if separate && value[0] == '-' {
            format(msg,"missing value for ",flag," (got option \x60",value,"\x60; use \x60",flag,"=",value,"\x60 for a dash-prefixed path)");
        } else { return value; }
    }
    usage_error(msg);
    return "";
}

fn reject_precompiled_plug() {
    write_stderr("wtime-run: --plug cannot be combined with a precompiled \x60.cwasm\x60 artifact; pass \x60--plug\x60 to \x60wtime-run compile\x60 or \x60wtime-run compose\x60 first\n");
    exit(1);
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
    usage_error(msg);
    return 0;
}

fn usage() -> const u8[:] {
    return "usage: wtime-run [--cache-dir DIR] [--plug [IMPORT=]PATH] [--max-threads N] [--allow-precompiled] [--spectre] [--fuel N] [--epoch-ms N] [--allow-loopback|--allow-net] [--env K=V] [--dir HOST[::GUEST]] [--ro-dir HOST[::GUEST]] MODULE.wasm|MODULE.cwasm [-- args...]\n       --allow-precompiled executes trusted native code with host privileges\n       wtime-run serve [--cache-dir DIR] [--plug [IMPORT=]PATH] [--allow-precompiled] [--workers N] [--pooling] [--pooling-max-instances N] [--fuel N] [--epoch-ms N] [--addr HOST:PORT] [--access-log] [--shutdown-timeout-ms N] [--no-http2] COMPONENT.wasm|COMPONENT.cwasm\n       wtime-run compose [--plug [IMPORT=]PATH] SOCKET.wasm -o OUTPUT.wasm\n       wtime-run compile [--cache-dir DIR] [--plug [IMPORT=]PATH] [--fuel] [--epoch|--epoch-ms [N]] [--spectre] INPUT.wasm -o OUTPUT.cwasm\n       wtime-run inspect FILE.wasm|FILE.wit\n       wtime-run check FILE.wasm|FILE.wit\n       wtime-run run MODULE.wasm [-- args...]\n";
}

fn compile_command(argv: u8[:][:]) {
    let compose = argv[1] == "compose";
    var plugs: Plug[>..] = [];
    var input: i64 = -1;
    var output: i64 = -1;
    var skip: i64 = 0;
    var cache: u8[>..] = [];
    var profile = waot::StoreProfile {};
    var i: i64 = 2;
    var msg: u8[>..] = [];
    while i < argv.len {
        let arg = argv[i];
        if arg == "--help" || arg == "-h" { write_stdout(usage()); return; }
        if arg == "--version" || arg == "-V" { print("wtime-run 0.15.0"); return; }
        if plug_option(arg) { parse_plug(argv,i,plugs); continue; }
        if !compose && path_flag(arg,false) == "--cache-dir" {
            cache.clear();
            cache.append(take_path(argv,i,"--cache-dir"));
            continue;
        }
        if !compose && arg == "--spectre" { profile.spectre = true; }
        else if !compose && (arg == "--epoch" || epoch_option(arg)) {
            profile.epoch = true;
            if arg == "--epoch-ms" && i+1 < argv.len {
                let _, numeric = parse_uint(argv[i+1]);
                if numeric { i += 1; }
            } else if starts_with(arg,"--epoch-ms=") {
                let _, valid = parse_uint(arg[11..]);
                if arg.len == 11 { msg.append("empty value for --epoch-ms"); break; }
                if !valid { format(msg,"invalid integer \x60",arg[11..],"\x60 for --epoch-ms"); break; }
            }
        }
        else if !compose && arg == "--fuel" { profile.fuel = true; }
        else if !compose && starts_with(arg,"--fuel=") {
            let _, valid = parse_uint(arg[7..]);
            if arg.len == 7 { msg.append("empty value for --fuel"); break; }
            if !valid { format(msg,"invalid integer \x60",arg[7..],"\x60 for --fuel"); break; }
            profile.fuel = true;
        } else if arg == "-o" || arg == "--output" {
            i += 1;
            if i == argv.len { format(msg,"missing value for ",arg); break; }
            if argv[i].len == 0 { format(msg, "empty value for ", arg); break; }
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
        } else if starts_with(arg,"-") { format(msg,"unknown ",argv[1]," option \x60",arg,"\x60"); break; }
        else if input >= 0 { format(msg,"unexpected extra argument \x60",arg,"\x60 for ",argv[1]); break; }
        else { input = i; }
        i += 1;
    }
    if msg.len == 0 && input < 0 { msg.append(if compose { "missing <socket.wasm> argument for compose" } else { "missing <input.wasm> argument for compile" }); }
    if msg.len == 0 && output < 0 { msg.append(if compose { "missing required \x60-o <output.wasm>\x60 option for compose" } else { "missing required \x60-o <output.cwasm>\x60 option for compile" }); }
    if msg.len > 0 {
        usage_error(msg);
    }
    let path = argv[input];
    let dest = argv[output][skip..];
    var raw: u8[>..] = [];
    if read_command_input(path, raw, msg) {
        let kind = waot::detect_precompiled_kind(raw);
        if compose && !wcomp::is_component_binary(raw) {
            format(msg, "\x60", path, "\x60 is not a WebAssembly Component Model binary");
        } else if kind != waot::PrecompiledKind.None {
            format(msg,"\x60",path,"\x60 is already a precompiled ",
                if kind == waot::PrecompiledKind.CoreModule { "Core WebAssembly module" } else { "WebAssembly Component" },
                " artifact; \x60wtime-run compile\x60 expects a Core WebAssembly module or Component Model binary");
        } else if !wcomp::is_component_binary(raw) && !starts_with(raw,"\x00asm\x01\x00\x00\x00") {
            format(msg,"\x60",path,"\x60 is not a recognized Core WebAssembly module or Component Model binary");
        } else if (compose || plugs.len > 0) && !compose_input(argv,path,plugs,raw,msg) {
            // Preserve the destination on any composition failure.
        } else if compose {
            write_command_output(dest, raw, msg);
        } else {
            var out: u8[>..] = [];
            var error: u8[>..] = [];
            if !wcomp::compile_artifact(raw,profile,out,error,cache) {
                format(msg,"failed to compile \x60",path,"\x60: ",error);
            } else { write_command_output(dest, out, msg); }
        }
    }
    if msg.len > 0 {
        write_stderr("wtime-run: "); write_stderr(msg); write_stderr("\n"); exit(1);
    }
}

struct Plug {
    arg: i64,
    offset: i64,
    path: i64,
}

fn plug_option(arg: const u8[:]) -> bool {
    return arg == "--plug" || starts_with(arg,"--plug=");
}

fn parse_plug(argv: u8[:][:], i: i64&, plugs: Plug[>..]&) {
    let val = take_path(argv,i,"--plug");
    let start = argv[i-1].len-val.len;
    var eq: i64 = 0;
    while eq < val.len && val[eq] != '=' { eq += 1; }
    if eq < val.len && (file_exists(val) || is_dir(val)) { eq = val.len; }
    if eq == 0 || eq+1 == val.len {
        var msg: u8[>..] = [];
        format(msg,if eq == 0 { "empty import name" } else { "empty component path" }," in --plug \x60",val,"\x60");
        usage_error(msg);
    }
    plugs.push(Plug { i-1,start,if eq == val.len { start } else { start+eq+1 } });
}

fn compose_input(argv: u8[:][:], path: const u8[:], plugs: const Plug[:], raw: u8[>..]&, msg: u8[>..]&) -> bool {
    if !wcomp::is_component_binary(raw) {
        if argv[1] == "compose" { format(msg,"\x60",path,"\x60 is not a WebAssembly Component Model binary"); }
        else { format(msg,"--plug requires a WebAssembly Component Model binary, but \x60",path,"\x60 is a Core WebAssembly module"); }
        return false;
    }
    var g = wcomp::Composer {};
    let e = wcomp::add_component(g,raw);
    if !wtype::err_is_ok(e) { format(msg,"failed to load socket \x60",path,"\x60 for composition: ",e.msg); return false; }
    var data: u8[>..] = [];
    for p in plugs {
        let spec = argv[p.arg];
        let file = spec[p.path..];
        let name = if p.offset == p.path { "" } else { spec[p.offset..p.path-1] };
        data.clear();
        if !read_command_input(file, data, msg, true) { return false; }
        if !wcomp::is_component_binary(data) {
            format(msg,"--plug \x60",file,"\x60 is not a WebAssembly Component Model binary");
            return false;
        }
        let err = wcomp::add_component(g,data);
        if !wtype::err_is_ok(err) { format(msg,"invalid --plug \x60",file,"\x60: ",err.msg); return false; }
        if !wcomp::plug_component(g,name) {
            if name.len == 0 { format(msg,"--plug \x60",file,"\x60 did not match any unsatisfied import"); }
            else { format(msg,"--plug \x60",spec[p.offset..],"\x60 could not be wired"); }
            return false;
        }
    }
    let built = wcomp::compose_bytes(g,raw);
    if !wtype::err_is_ok(built) {
        let kind = if built.kind == wtype::ErrorKind.ResourceLimit { "LimitExceeded" } else { wtype::error_kind_name(built.kind) };
        format(msg,"component composition failed: ",kind,": ",built.msg);
        return false;
    }
    return true;
}
