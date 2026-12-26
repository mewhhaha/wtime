import std;
import binary;
import os;
import wasi.tool_files;
import wasi.cli_error;
import types.error;
import types.features;
import types.types;
import types.parallel;
import decode.module;
import decode.decoder;
import validate.validator;
import runtime.digest;
import aot.cache;
import aot.store_incremental;
import aot.options;
import build_driver;
import aot.standalone_imports;
import aot.host_module;
import aot.x64_process;
import aot.pgo;
import aot.x64_counts;
import aot.elf;
import aot.x64_codegen;
import aot.c_host_range;
import aot.x64_parallel;
import aot.library;
import aot.a64_codegen;
import aot.a64_parallel;
import aot.macos_program;
import aot.c_codegen;

let PROCESS_SUPPORT = embed_file("process.wasm");
let MACOS_SUPPORT = embed_file("process_macos.wasm");
let NUMBER_SUPPORT = embed_file("numbers.wasm");
let AOT_ID = embed_file("aot.id");

let WTIME_AOT_VERSION: const u8[:] = "0.18.56-goose";

fn fail_aot(code: i32, msg: const u8[:]) {
    var out: u8[>..] = [];
    format(out, "wtime-aot: ", msg, "\n");
    write_stderr(out);
    exit(code);
}

fn fail_validation(backend: const u8[:], build: bool, err: const wtype::Error&) {
    var msg: u8[>..] = [];
    var code: i32 = 1;
    if backend == "x64" {
        if err.kind == wtype::ErrorKind.DisabledFeature || err.kind == wtype::ErrorKind.ResourceLimit {
            code = 4;
            msg.append("x64: ");
        } else {
            msg.append("invalid wasm: ");
        }
    } else if backend == "aarch64" {
        msg.append("aarch64: validation failed: ");
    } else {
        msg.append("invalid module: ");
    }
    wtype::format_error(msg, err);
    waot::option_error(build, code, msg);
}

fn size_error(msg: u8[>..]&, input: const u8[:], native: bool, size: u64, limit: u64) {
    if native { msg.append("x64: "); }
    format(msg,input,": input size");
    if size > limit { format(msg," (",size," B)"); }
    format(msg," exceeds ",if native { "x64 " } else { "" },"maximum module limit (",limit," B)\n");
    write_stderr(msg);
    exit(if native { 4 } else { 1 });
}

// The previous compiler exposes whole-file reads only. The Linux launcher
// supplies stat information before that read and resolves input symlinks.
fn read_module(input: const u8[:], native: bool, build: bool, launcher: bool, raw: u8[>..]&) {
    let limit: u64=if native { 67108864 } else { 268435456 };
    if !launcher && (wpath::DESKTOP || wpath::NATIVE_HOST) {
        var size: u64 = 0;
        let rc = wpath::read_regular(input,limit,raw,size);
        if rc >= 0 { return; }
        var msg: u8[>..] = [];
        if build { msg.append("wtime-aot build: "); }
        else if native { msg.append("wtime-aot: "); }
        if rc == -27 || rc == -10002 { size_error(msg,input,native,size,limit); }
        format(msg,input,": ");
        if (wpath::DESKTOP && rc == -1) || rc == -10001 { msg.append("input must be a regular file (refusing FIFO, device, or directory)"); }
        else { wwasi::cli_os_error(msg,rc); }
        msg.push(10);
        write_stderr(msg);
        exit(1);
    }
    if !launcher {
        if !file_exists(input) || !read_file(input, raw) {
            var msg: u8[>..] = [];
            if build { msg.append("wtime-aot build: "); }
            else if native { msg.append("wtime-aot: "); }
            format(msg, "failed to read ", input, "\n");
            write_stderr(msg);
            exit(1);
        }
        if (raw.len as u64) > limit { fail_aot(if native { 4 } else { 1 }, "input size exceeds maximum module limit"); }
        return;
    }
    var path: u8[>..]=[];
    if !env("WTIME_INPUT_REAL",path) { path.append(input); }
    var meta: u8[>..]=[];
    var msg: u8[>..]=[];
    if build { msg.append("wtime-aot build: "); }
    else if native { msg.append("wtime-aot: "); }
    if env("WTIME_INPUT_SIZE",meta) {
        if meta=="missing" {
            format(msg,input,": No such file or directory (os error 2)\n");
            write_stderr(msg);
            exit(1);
        }
        if meta=="nonregular" {
            format(msg,input,": input must be a regular file (refusing FIFO, device, or directory)\n");
            write_stderr(msg);
            exit(1);
        }
        var size: u64=0;
        for b in meta {
            if b<'0' || b>'9' { fail_aot(1,"invalid input size"); }
            size=size*10+(b-'0');
        }
        if size > limit { size_error(msg,input,native,size,limit); }
        var inherited: u8[>..] = [];
        if env("WTIME_INPUT_FD",inherited) && inherited == "1" {
            if size > 0 { let _ = read_stdin(raw,size as i64); }
            if (raw.len as u64) != size {
                format(msg,"failed to read ",input,"\n");
                write_stderr(msg);
                exit(1);
            }
            return;
        }
    }
    if !file_exists(path) || !read_file(path,raw) {
        format(msg,"failed to read ",input,"\n");
        write_stderr(msg);
        exit(1);
    }
    if (raw.len as u64)>limit { fail_aot(if native { 4 } else { 1 },"input size exceeds maximum module limit"); }
}

// The compiler in the Linux x64 package has address space for modules with more
// instructions than the interpreter takes. See AOT_HOST_PAGES in scripts/build.py.
fn compiler_limits() -> wtype::ResourceLimits {
    var limits = wtype::limits_default();
    if wpath::NATIVE_HOST && wbuild::DEFAULT_BACKEND == "x64" { limits.max_instructions = 40000000; }
    return limits;
}

// Read the --host module and offer its function exports to the program.
fn load_host(path: const u8[:], options: const waot::Options&) {
    if options.build || options.cdylib || (options.backend != "x64" && options.backend != "aarch64") {
        fail_aot(2, "--host needs a standalone executable for x64, aarch64 or aarch64-macos");
    }
    if !file_exists(path) || !read_file(path, waot::HOST_MODULE) || waot::HOST_MODULE.len == 0 {
        var msg: u8[>..] = [];
        format(msg, "failed to read the --host module ", path);
        fail_aot(1, msg);
    }
    var host = wdec::Module {};
    let feats = wtype::features_all_phase3_core();
    let lims = compiler_limits();
    let err = wdec::decode_module(waot::HOST_MODULE, feats, lims, host);
    if !wtype::err_is_ok(err) { fail_validation("x64", false, err); }
    for ex in host.exports {
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let name = wdec::mod_slice(host, ex.name);
        if name == "_start" { continue; }
        // Programs import wtime's own functions from env under these names.
        if starts_with(name, "gs_") || starts_with(name, "wt_") || waot::process_import(name) {
            var msg: u8[>..] = [];
            format(msg, "the --host module exports ", name, ", a name that wtime reserves");
            fail_aot(1, msg);
        }
        waot::HOST_NAMES.append(name);
        waot::HOST_NAMES.push('\n');
    }
}

fn read_pgo_direct(path: const u8[:], build: bool, data: u8[>..]&) {
    var msg: u8[>..] = [];
    var size: u64 = 0;
    let rc = wpath::read_regular(path, waot::PGO_LIMIT as u64, data, size);
    if rc == -10002 {
        if size > (waot::PGO_LIMIT as u64) {
            format(msg, "pgo: ", path, " (", size, " B) exceeds cap ", waot::PGO_LIMIT, " B");
        } else {
            format(msg, "pgo: ", path, " exceeds cap ", waot::PGO_LIMIT, " B");
        }
    } else if rc == -10001 {
        format(msg, "pgo: ", path, " must be a regular file");
    } else if rc < 0 {
        format(msg, "pgo: failed to open ", path, ": ");
        wwasi::cli_os_error(msg, rc);
    } else {
        waot::check_profile(data, msg);
    }
    if msg.len > 0 { waot::option_error(build, 1, msg); }
}

fn write_function_map(path: const u8[:]) {
    if !waot::x64_map_functions { return; }
    var name: u8[>..] = [];
    format(name, path, ".map");
    if !write_file(name, waot::x64_map_text) { write_stderr("wtime-aot: cannot write the function map\n"); exit(1); }
}

fn write_artifact(path: const u8[:], artifact: const u8[:], cached: bool, stage: bool,
                  cache_dir: const u8[:] = "", cache_key: const u8[:] = "") {
    var msg: u8[>..] = [];
    if cached && !stage && wpath::NATIVE_HOST && cache_dir.len > 0 && cache_key.len > 0 {
        var digest: u8[>..] = [];
        waot::sidecar_digest(artifact, digest, true);
        digest.push('\n');
        let name = path[cache_dir.len + 1 + cache_key.len + 1 ..];
        if wpath::publish_cache_entry(cache_dir, cache_key, name, artifact, digest, msg) {
            write_stdout(path);
            write_stdout("\n");
            return;
        }
        if msg.len == 0 { format(msg, "failed to write ", path); }
        waot::option_error(true, 1, msg);
    }
    if (wpath::DESKTOP || (wpath::NATIVE_HOST && !stage)) && !cached {
        if wpath::write_output(path,artifact,msg) { return; }
    } else if waot::publish(path,artifact,cached,stage) { return; }
    if msg.len == 0 { format(msg,"failed to write ",path); }
    fail_aot(1,msg);
}

fn resolve_isa(backend: const u8[:], cpu: const u8[:], is_build: bool) -> i32 {
    var profile: i32=0;
    if backend=="x64" {
        profile=waot::x64_profile(cpu);
        if profile==0 {
            var msg: u8[>..]=[];
            msg.append("unsupported --target-cpu ");
            waot::option_quote(msg,cpu);
            msg.append(" for --backend x64 (expected native, x86-64-v2, generic, x86-64-v3, x86-64-v4, znver<N>, or haswell+)");
            waot::option_error(is_build,1,msg);
        }
        if wpath::DESKTOP { waot::option_error(is_build,1,"wtime-aot --backend x64 is only supported on Linux x86_64 LP64 hosts"); }
    }
    return profile;
}

// Legacy integer wrappers use a singleton instance outside the Library
// Protocol. Keep these symbols opt-in and separate in the artifact cache.
fn direct_exports() -> bool {
    var value: u8[>..] = [];
    return env("WTIME_AOT_DIRECT_EXPORTS",value) && value == "1";
}

// Sign with the program's name, like a system linker. The cache gives
// every program the same name.
fn finish_macos(imports: const waot::MacImports&, path: const u8[:], cached: bool, artifact: u8[>..]&) {
    var start = path.len;
    while start > 0 && path[start-1] != '/' { start -= 1; }
    var image: u8[>..] = [];
    let err = waot::macho_program(imports, artifact, if cached { "program" } else { path[start..] }, image);
    if !wtype::err_is_ok(err) { fail_aot(2, err.msg); }
    artifact.clear();
    artifact.append(image);
}

fn run_aot_compile(
    options: const waot::Options&,
    argv: u8[:][:],
    start: i64,
    backend: const u8[:],
    native: bool,
    is_build: bool,
    launcher: bool,
    input_path: const u8[:],
    cpu: const u8[:],
    c_opt_in: u8,
    init_export: const u8[:],
    profile: i32,
    raw: u8[>..]&,
    out_path: const u8[:],
    profile_data: const u8[:],
    pgo: waot::Pgo&?,
    inc_root: const u8[:] = "",
    inc_config: const u8[:] = "",
    tools: wbuild::Toolchain&? = null,
    cache_key: const u8[:] = "",
) {
    let cdylib = options.cdylib;
    let guards = options.guards;
    let spectre = options.spectre;
    var c_opt = c_opt_in;
    if options.host != 0 { load_host(argv[options.host], options); }
    let support = if options.macos { MACOS_SUPPORT } else { PROCESS_SUPPORT };
    var imports = waot::MacImports {};
    var platform: u32[>..] = [];
    if options.macos && !waot::macos_words(imports,platform) { fail_aot(2,"invalid macOS host layer"); }
    let validating = clock_ns();
    if (backend == "x64" || backend == "aarch64") && !options.incremental && (!cdylib || !direct_exports()) && !options.debug && !spectre
        && options.generate == 0 && options.profile == 0 && raw.len >= waot::parallel_bytes(options, backend == "x64") {
        var pm = wdec::Module {};
        var partifact: u8[>..] = [];
        let p_ok, p_err = if backend == "x64" {
            waot::try_compile_x64_parallel(raw, options, argv, init_export, NUMBER_SUPPORT, PROCESS_SUPPORT, partifact, pm, profile)
        } else {
            waot::try_compile_a64_parallel(raw, options, argv, init_export, NUMBER_SUPPORT, support, partifact, pm, platform)
        };
        if p_ok {
            if !wtype::err_is_ok(p_err) {
                if p_err.kind == wtype::ErrorKind.Link { fail_aot(4, p_err.msg); }
                var msg: u8[>..] = [];
                wtype::format_error(msg, p_err);
                fail_aot(2, msg);
            }
            if options.macos { finish_macos(imports, out_path, is_build, partifact); }
            waot::check_time(options, start);
            let writing = clock_ns();
            write_artifact(out_path, partifact, is_build, launcher, inc_root, cache_key);
            write_function_map(out_path);
            let end = clock_ns();
            raw.clear();
            if env("WTIME_AOT_TIMINGS", raw) && raw == "1" {
                var report: u8[>..] = [];
                format(report, "wtime-aot: validate=0ns admit=0ns ssa_opt=n/a regalloc=n/a emit=",
                    writing - validating, "ns link=included-in-emit write=", end - writing,
                    "ns total=", end - start, "ns\n");
                write_stderr(report);
            }
            return;
        }
    }
    let feats = wtype::features_all_phase3_core();
    let lims = compiler_limits();
    // Profiles count instructions of the original body, so keep it for them.
    var m = wdec::Module { split_host_tail: backend == "x64" && !cdylib && !options.debug && !options.incremental
        && options.generate == 0 && options.profile == 0, .. };
    let ed = wdec::decode_module(raw, feats, lims, m);
    if !wtype::err_is_ok(ed) {
        if tools { wbuild::cleanup(tools); }
        fail_validation(backend, is_build, ed);
    }
    if options.count_blocks != 0 {
        waot::x64_count_path.append(argv[options.count_blocks]);
        waot::x64_count_size = m.insns.len;
        if !waot::make_counts(raw, m.insns.len) { fail_aot(1, "--count-blocks: cannot write the file for the counts"); }
    }
    if options.block_counts != 0 && !waot::read_counts(argv[options.block_counts], raw, m.insns.len) {
        fail_aot(1, "--block-counts: not a file with counts of this module");
    }
    // A Goose library needs its initializer before the first exported call.
    // Install it before validation so the normal Wasm start signature rule applies.
    if init_export.len > 0 {
        if m.has_start { fail_aot(1, "module already has a start function"); }
        for ex in m.exports {
            if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(m, ex.name) == init_export {
                m.has_start = true;
                m.start_func = ex.index;
                break;
            }
        }
        if !m.has_start { fail_aot(1, "initializer function not found"); }
    }
    let ev = wval::validate_for_codegen(m, feats, lims, false, backend == "x64");
    if !wtype::err_is_ok(ev) {
        if tools { wbuild::cleanup(tools); }
        fail_validation(backend, is_build, ev);
    }

    let admitting = clock_ns();
    if native { waot::check_native_module(options, m); }
    if native && !cdylib { waot::check_standalone_imports(options,m,support); }
    if cdylib {
        var error: u8[>..] = [];
        if waot::callback_error(options,m,error) {
            if tools { wbuild::cleanup(tools); }
            waot::option_error(is_build,if native { 4 } else { 1 },error);
        }
    }
    if native {
        for ex in m.exports {
            if !cdylib && ex.kind == wtype::ExternalKind.Memory &&
                waot::library_role(wdec::mod_slice(m,ex.name)) == waot::VIEW_RW {
                fail_aot(4,"squid:host_rw requires a cdylib");
            }
            if ex.kind == wtype::ExternalKind.Table || ex.kind == wtype::ExternalKind.Tag {
                var msg: u8[>..] = [];
                format(msg, backend, ": unsupported export \"", wdec::mod_slice(m, ex.name),
                    "\" (", wtype::external_kind_name(ex.kind), ")");
                fail_aot(4, msg);
            }
        }
    }
    if native && !cdylib { waot::check_entry(options,m); }
    let pg_bind = pgo;
    if pg_bind && (pg_bind.path.len != 0 || profile_data.len != 0) {
        var profile_error: u8[>..] = [];
        waot::bind_profile(pg_bind,m,raw,profile_data,profile_error);
        if profile_error.len > 0 { waot::option_error(is_build,1,profile_error); }
        if profile_data.len != 0 { waot::pgo_text_order(profile_data,pg_bind.order); }
    }
    if tools { if clock_ns()-start >= options.budget_ns { wbuild::cleanup(tools); } }
    waot::check_time(options,start);
    let emitting = clock_ns();
    var artifact: u8[>..] = [];
    var ce = wtype::err_ok();
    var inc = waot::StoreSession {};
    var snapshot: u8[>..] = [];
    if backend == "x64" {
        if options.incremental && inc_root.len != 0 {
            var key: u8[>..] = [];
            key.append("WTIME-GOOSE-BASELINE-V2/");
            key.append(inc_config);
            if waot::session_module_key(raw,key,inc.next) {
                format(snapshot,inc_root,"/x64-inc-");
                wrt::digest_hex(inc.next,snapshot);
                snapshot.append(".bin");
                inc.enabled = true;
                let jobs = if options.jobs == 0 { 0 } else { waot::x64_parse_jobs(argv[options.jobs]) };
                if init_export.len == 0 && (jobs > 1 || (jobs == 0 && raw.len >= 131072)) {
                    inc.lanes = wtype::map_available();
                    if jobs > 0 && inc.lanes > jobs { inc.lanes = jobs; }
                    if inc.lanes > 16 { inc.lanes = 16; }
                    if inc.lanes < 1 { inc.lanes = 1; }
                }
                if file_exists(snapshot) { let _ = read_file(snapshot,inc.previous); }
            }
        }
        var pre_hr: u64[>..] = [];
        if cdylib && !spectre && m.memories.len > 1 {
            waot::chr_precompute_x64_plans(m, pre_hr);
        }
        ce = waot::compile_x64_elf(m, cdylib, guards, NUMBER_SUPPORT, PROCESS_SUPPORT, pgo, artifact, spectre, options.debug, options.small, pre_hr, profile, &inc, cdylib && direct_exports(), options.compress, options.typed_callbacks, options.baseline && !options.incremental && options.profile == 0);
    } else if backend == "aarch64" {
        let pg_a64 = pgo;
        if pg_a64 {
            ce = waot::compile_aarch64_elf(m, cdylib, NUMBER_SUPPORT, support, pg_a64, artifact, options.debug, options.small, spectre, platform, options.compress, null, options.macos);
        } else {
            var empty_pgo = waot::Pgo { small: options.small, .. };
            ce = waot::compile_aarch64_elf(m, cdylib, NUMBER_SUPPORT, support, empty_pgo, artifact, options.debug, options.small, spectre, platform, options.compress, null, options.macos);
        }
    } else if backend == "c" {
        var dir: u8[>..]=[];
        if is_build {
            if tools { dir.append(tools.stage); }
            else if !env("WTIME_C_STAGE",dir) || dir.len==0 { fail_aot(1,"missing C staging directory"); }
        } else { dir.append(out_path); }
        var split = is_build;
        if tools { split = false; }
        ce=waot::compile_c99(m,dir,guards,spectre,start,options.budget_ns,split,c_opt=='a');
        if !wtype::err_is_ok(ce) {
            if is_build {
                if tools { wbuild::cleanup(tools); }
                var msg: u8[>..]=[];
                format(msg,"wtime-aot build: ",ce.msg,"\n");
                write_stderr(msg);
                exit(1);
            }
            fail_aot(1,ce.msg);
        }
        if is_build {
            if c_opt=='a' {
                c_opt='2';
                for body in m.bodies { if body.insns_len>=3000 { c_opt='1'; break; } }
            }
            if tools { wbuild::finish(tools,options,cpu,c_opt,out_path,start); exit(0); }
            var reply: u8[>..]=[];
            reply.append("cc ");
            reply.push(c_opt);
            format(reply," ",cpu);
            format(reply," ",out_path);
            write_stdout(reply);
        }
        exit(0);
    } else {
        fail_aot(1, "backend must be x64, aarch64, or c");
    }
    if !wtype::err_is_ok(ce) {
        if native && ce.kind == wtype::ErrorKind.Link { fail_aot(4,ce.msg); }
        var msg: u8[>..] = [];
        wtype::format_error(msg, ce);
        fail_aot(2, msg);
    }
    if options.macos { finish_macos(imports, out_path, is_build, artifact); }

    waot::check_time(options,start);
    if inc.enabled && inc.next.len > 32 {
        var sum: u8[>..] = [];
        wrt::sha256(inc.next,sum);
        inc.next.append(sum);
        waot::check_time(options,start);
        let _ = wpath::replace_file(snapshot,inc.next);
        waot::check_time(options,start);
    }
    let writing = clock_ns();
    write_artifact(out_path, artifact, is_build, launcher && (native || is_build), inc_root, cache_key);
    write_function_map(out_path);
    let end = clock_ns();
    raw.clear();
    if env("WTIME_AOT_TIMINGS", raw) && raw == "1" {
        var report: u8[>..] = [];
        if options.incremental {
            format(report, "wtime-aot x64 baseline: reused=",inc.reused," compiled=",m.bodies.len-inc.reused," workers=",inc.lanes," worker_bodies=",inc.from_workers,"\n");
        }
        format(report, "wtime-aot: validate=", admitting - validating, "ns admit=", emitting - admitting,
            "ns ssa_opt=n/a regalloc=n/a emit=", writing - emitting, "ns link=included-in-emit write=",
            end - writing, "ns total=", end - start, "ns\n");
        let pg_end = pgo;
        if pg_end && pg_end.mixed {
            format(report, "x64: direct=", m.bodies.len - pg_end.hot_count, "/", m.bodies.len,
                " hot=", pg_end.hot_count, " fallback=0\n");
        }
        write_stderr(report);
    }
    return;
}

fn run_with_cache(
    options: const waot::Options&,
    argv: u8[:][:],
    start: i64,
    backend: const u8[:],
    native: bool,
    launcher: bool,
    input_path: const u8[:],
    cpu: const u8[:],
    c_opt: u8,
    init_export: const u8[:],
    profile: i32,
    raw: u8[>..]&,
    profile_data: const u8[:],
    pgo: waot::Pgo&?,
) {
    let cdylib = options.cdylib;
    let guards = options.guards;
    let spectre = options.spectre;
    var cache_dir: u8[>..] = [];
    cache_dir.append(argv[options.cache]);
    if cache_dir.len == 0 { waot::option_error(true, 1, "build requires --cache DIR"); }
    let native_cache = !launcher && wpath::NATIVE_HOST;
    if native_cache {
        var resolved: u8[>..] = [];
        var err_msg: u8[>..] = [];
        if !wpath::ensure_cache_dir(cache_dir, resolved, err_msg) {
            waot::option_error(true, 1, err_msg);
        }
        cache_dir.clear();
        cache_dir.append(resolved);
    } else {
        var root: u8[>..]=[];
        if launcher && env("WTIME_CACHE_ROOT",root) {
            cache_dir.clear();
            cache_dir.append(root);
        }
        if !make_dir(cache_dir) { fail_aot(1,"failed to create cache directory"); }
        if wpath::DESKTOP {
            var absolute: u8[>..] = [];
            if !wpath::canonical_directory(cache_dir,absolute) { waot::option_error(true,1,"failed to resolve cache directory"); }
            cache_dir.clear();
            cache_dir.append(absolute);
        }
    }
    var key: u8[>..] = [];
    var tag: u8[>..] = [];
    // Older executables may have silently stubbed an unsupported import.
    let revision = if backend == "x64" {
        if !cdylib { "/25/" } else if spectre { "/24/" } else { "/23/" }
    } else if backend == "aarch64" {
        if !cdylib { "/25/" } else if spectre { "/22/" } else { "/21/" }
    } else if backend == "c" && spectre { "/9/" } else { "/8/" };
    format(tag, WTIME_AOT_VERSION, revision, backend, if options.macos { "-macos" } else { "" }, "/", profile, "/", cdylib,
        "/", guards, "/", spectre, "/false/", init_export.len, "/", init_export, "/");
    if backend == "x64" && cdylib {
        if options.typed_callbacks { tag.append("typed-v1/"); }
        tag.append(if direct_exports() { "direct/" } else { "protocol/" });
    }
    let pg = pgo;
    if pg {
        if profile_data.len != 0 { tag.append("ranked-v2/"); }
        format(tag, pg.mixed, "/", pg.path.len, "/", pg.path, "/", profile_data.len, "/");
    } else {
        format(tag, false, "/0//", profile_data.len, "/");
    }
    var driver = wbuild::Toolchain {};
    let desktop = wpath::DESKTOP && backend=="c";
    if desktop {
        wbuild::identify(driver,options,cache_dir,cpu,start);
        tag.append(AOT_ID);
    }
    if backend=="c" {
        var toolchain: u8[>..]=[];
        if desktop { toolchain.append(driver.identity); }
        else if !launcher || !env("WTIME_C_TOOLCHAIN",toolchain) || toolchain.len==0 {
            fail_aot(1,"C builds require the wtime-aot launcher and a C compiler");
        }
        tag.push(c_opt);
        format(tag,"/",cpu.len,"/",cpu,"/",toolchain.len,"/",toolchain,"/");
    }
    if backend == "x64" { tag.append(AOT_ID); }
    if backend == "x64" && options.baseline {
        tag.append(if options.incremental { "/baseline-inc/" } else { "/baseline/" });
    }
    tag.append(profile_data);
    let config_length = tag.len;
    waot::sha256_pair_fast_hex(tag, raw, key);
    var build_out_path: u8[>..] = [];
    build_out_path.append(cache_dir);
    build_out_path.push(wpath::SEPARATOR);
    build_out_path.append(key);
    let artifact_name: const u8[:] = if cdylib { "library.so" } else { "program" };
    if !native_cache && !make_dir(build_out_path) {
        if desktop { wbuild::cleanup(driver); }
        fail_aot(1,"failed to create cache entry");
    }
    build_out_path.push(wpath::SEPARATOR);
    build_out_path.append(artifact_name);
    var refresh: u8[>..]=[];
    if desktop && clock_ns()-start >= options.budget_ns { wbuild::cleanup(driver); }
    waot::check_time(options,start);
    if native_cache {
        var expected_sha: u8[>..] = [];
        var cached_art: u8[>..] = [];
        let hit_rc = wpath::read_cache_entry(cache_dir, key, artifact_name, expected_sha, cached_art);
        if hit_rc == 2 {
            waot::check_time(options, start);
            write_stdout(build_out_path);
            write_stdout("\n");
            exit(0);
        }
        if hit_rc == 1 {
            var digest: u8[>..] = [];
            waot::sidecar_digest(cached_art, digest, true);
            digest.push('\n');
            if digest == expected_sha {
                waot::check_time(options, start);
                write_stdout(build_out_path);
                write_stdout("\n");
                exit(0);
            }
        }
    } else if !(launcher && env("WTIME_CACHE_REFRESH",refresh)) && waot::cache_hit(build_out_path) {
        if desktop { wbuild::cleanup(driver); }
        waot::check_time(options,start);
        if launcher { write_stdout("hit "); write_stdout(build_out_path); }
        else { write_stdout(build_out_path); write_stdout("\n"); }
        exit(0);
    }
    if desktop {
        run_aot_compile(options, argv, start, backend, native, true, launcher, input_path, cpu, c_opt, init_export, profile, raw, build_out_path, profile_data, pgo, cache_dir, tag[..config_length], &driver, key);
        return;
    }
    run_aot_compile(options, argv, start, backend, native, true, launcher, input_path, cpu, c_opt, init_export, profile, raw, build_out_path, profile_data, pgo, cache_dir, tag[..config_length], null, key);
}

fn compile_worker(slot: i64, total: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    if tag == waot::MERKLE_JOB { return waot::merkle256k_worker(slot, total, input, tag, out); }
    if (tag & waot::A64_JOB) != 0 { return waot::a64_aot_worker(slot, total, input, tag, out); }
    if (tag&waot::BASELINE_JOB) == 0 { return waot::x64_aot_worker(slot,total,input,tag,out); }
    if input.len < 36 { return false; }
    let count = binary::u32le(input,0) as i64;
    if count > input.len-36 { return false; }
    let raw = input[36+count..];
    let feats = wtype::features_all_phase3_core();
    let limits = compiler_limits();
    var m = wdec::Module {};
    let ed = wdec::decode_module(raw,feats,limits,m);
    if !wtype::err_is_ok(ed) || m.bodies.len != count { return false; }
    let ev = wval::validate_for_codegen(m,feats,limits,false,true);
    if !wtype::err_is_ok(ev) { return false; }
    var session = waot::StoreSession { enabled:true,lane:slot,.. };
    session.next.append(input[4..36]);
    session.owners.append(input[36..36+count]);
    var unused: u8[>..] = [];
    let cdylib = (tag&2) != 0;
    let err = waot::compile_x64_elf(m,cdylib,(tag&1) != 0,NUMBER_SUPPORT,PROCESS_SUPPORT,null,
        unused,false,false,false,[],((tag&0xffff)>>2) as i32,&session,cdylib && direct_exports());
    if !wtype::err_is_ok(err) { return false; }
    out.append(session.next);
    return true;
}

fn main() {
    if wtype::dispatch_blob_worker(compile_worker) { return; }
    let start = clock_ns();
    var argv = args();
    let direct = argv.len > 1 && argv[1] == "--wt-direct";
    if argv.len==3 && argv[1]=="--host-digest" {
        var image: u8[>..]=[];
        if !read_file(argv[2],image) { fail_aot(1,"failed to read linked library"); }
        var digest: u8[>..]=[];
        waot::sidecar_digest(image,digest,true);
        digest.push('\n');
        write_stdout(digest);
        exit(0);
    }
    let plan=argv.len>1 && argv[1]=="--host-plan";
    let launcher=argv.len>1 && argv[1]=="--host-publish";
    var options=waot::Options {};
    waot::parse_options(argv,if direct || launcher || plan { 2 } else { 1 },options,wbuild::DEFAULT_BACKEND,wbuild::default_program());
    let is_build=options.build;
    if options.typed_callbacks && direct_exports() {
        waot::option_error(is_build,2,"--typed-callbacks is incompatible with WTIME_AOT_DIRECT_EXPORTS=1");
    }
    if options.profile == 0 {
        waot::check_target(options,argv);
        waot::x64_trusted_memory = options.trusted_memory;
        waot::x64_huge_pages = options.huge_pages;
    waot::x64_optimize = options.optimize;
    waot::x64_stack_mib = options.stack_mib;
    waot::x64_map_functions = options.function_map;
        if is_build { waot::check_time(options,start); }
        if plan { waot::launcher_plan(options); exit(0); }
        let backend=options.backend[..];
        let native=backend=="x64" || backend=="aarch64";
        let input_path=argv[options.input];
        let cpu: const u8[:] = if options.cpu!=0 { argv[options.cpu] } else { "native" };
        let c_opt: u8=if options.c_opt==0 { 'a' } else { options.c_opt };
        let init_export: const u8[:] = if options.init!=0 { argv[options.init] } else { "" };
        let profile = resolve_isa(backend,cpu,is_build);
        var raw: u8[>..] = [];
        waot::check_time(options,start,input_path);
        read_module(input_path,native,is_build,launcher,raw);
        waot::check_time(options,start,input_path);
        if backend=="c" && !options.cdylib { fail_aot(2,"--backend c currently requires --cdylib"); }
        if options.generate != 0 {
            var pgo = waot::Pgo {};
            pgo.path.append(argv[options.generate]);
            pgo.small = options.small;
            if is_build {
                run_with_cache(options, argv, start, backend, native, launcher, input_path, cpu, c_opt, init_export, profile, raw, [], &pgo);
            } else {
                let out_path: const u8[:] = if options.output != 0 { argv[options.output] } else { "" };
                if out_path.len == 0 { fail_aot(1, "missing -o output path"); }
                run_aot_compile(options, argv, start, backend, native, false, launcher, input_path, cpu, c_opt, init_export, profile, raw, out_path, [], &pgo);
            }
            return;
        }
        if is_build {
            run_with_cache(options, argv, start, backend, native, launcher, input_path, cpu, c_opt, init_export, profile, raw, [], null);
        } else {
            let out_path: const u8[:] = if options.output != 0 { argv[options.output] } else { "" };
            if out_path.len == 0 { fail_aot(1, "missing -o output path"); }
            run_aot_compile(options, argv, start, backend, native, false, launcher, input_path, cpu, c_opt, init_export, profile, raw, out_path, [], null);
        }
        return;
    }

    var profile_data: u8[>..]=[];
    if !launcher && !plan && wpath::NATIVE_HOST {
        read_pgo_direct(argv[options.profile], is_build, profile_data);
    } else {
        var size: u8[>..]=[];
        if (launcher || plan) && !env("WTIME_PGO_SIZE",size) && plan {
            write_stdout("profile ");
            write_stdout(argv[options.profile]);
            exit(0);
        }
        waot::read_pgo_file(argv[options.profile],is_build,size,profile_data);
    }
    waot::check_target(options,argv);
    waot::x64_trusted_memory = options.trusted_memory;
    waot::x64_huge_pages = options.huge_pages;
    waot::x64_optimize = options.optimize;
    waot::x64_stack_mib = options.stack_mib;
    waot::x64_map_functions = options.function_map;
    if is_build { waot::check_time(options,start); }
    if plan { waot::launcher_plan(options); exit(0); }
    let backend=options.backend[..];
    let native=backend=="x64" || backend=="aarch64";
    let input_path=argv[options.input];
    let cpu: const u8[:] = if options.cpu!=0 { argv[options.cpu] } else { "native" };
    let c_opt: u8=if options.c_opt==0 { 'a' } else { options.c_opt };
    let init_export: const u8[:] = if options.init!=0 { argv[options.init] } else { "" };
    var pgo=waot::Pgo {};
    if options.generate!=0 { pgo.path.append(argv[options.generate]); }
    pgo.small=options.small;
    pgo.mixed=options.baseline && options.profile!=0;
    let profile = resolve_isa(backend,cpu,is_build);
    var raw: u8[>..] = [];
    waot::check_time(options,start,input_path);
    read_module(input_path,native,is_build,launcher,raw);
    waot::check_time(options,start,input_path);
    if backend=="c" && !options.cdylib { fail_aot(2,"--backend c currently requires --cdylib"); }
    if is_build {
        run_with_cache(options, argv, start, backend, native, launcher, input_path, cpu, c_opt, init_export, profile, raw, profile_data, &pgo);
    } else {
        let out_path: const u8[:] = if options.output != 0 { argv[options.output] } else { "" };
        if out_path.len == 0 { fail_aot(1, "missing -o output path"); }
        run_aot_compile(options, argv, start, backend, native, false, launcher, input_path, cpu, c_opt, init_export, profile, raw, out_path, profile_data, &pgo);
    }
}
