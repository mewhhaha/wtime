import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import runtime.digest;
import aot.cache;
import aot.pgo;
import aot.elf;
import aot.x64_codegen;
import aot.library;
import aot.a64_codegen;
import aot.c_codegen;
import aot.rust_codegen;

let PROCESS_SUPPORT = embed_file("process.wasm");
let NUMBER_SUPPORT = embed_file("numbers.wasm");

let WTIME_AOT_VERSION: const u8[:] = "0.15.0-goose";

let AOT_HELP: const u8[:] =
    "usage: wtime-aot module.wasm -o out [--backend x64|aarch64|c|rust] [--cdylib] [--init-export NAME]\n       wtime-aot build module.wasm --cache DIR [--backend x64|aarch64|c|rust] [--cdylib]\n\nOptimization is automatic. --baseline is accepted for compatibility.\nStandalone x64 profiles use --pgo-gen PATH or --pgo-use PATH.\n";

fn fail_aot(code: i32, msg: const u8[:]) {
    var out: u8[>..] = [];
    format(out, "wtime-aot: ", msg, "\n");
    write_stderr(out);
    exit(code);
}

// The previous compiler exposes whole-file reads only. The Linux launcher
// supplies stat information before that read and resolves input symlinks.
fn read_module(input: const u8[:], native: bool, build: bool, launcher: bool, raw: u8[>..]&) {
    let limit: u64=if native { 67108864 } else { 268435456 };
    var path: u8[>..]=[];
    if !launcher || !env("WTIME_INPUT_REAL",path) { path.append(input); }
    var meta: u8[>..]=[];
    var msg: u8[>..]=[];
    if build { msg.append("wtime-aot build: "); }
    else if native { msg.append("wtime-aot: "); }
    if launcher && env("WTIME_INPUT_SIZE",meta) {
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
        if size>limit {
            if native { msg.append("x64: "); }
            format(msg,input,": input size (",size," B) exceeds ",if native { "x64 " } else { "" },
                   "maximum module limit (",limit," B)\n");
            write_stderr(msg);
            exit(if native { 4 } else { 1 });
        }
    }
    if !file_exists(path) || !read_file(path,raw) {
        format(msg,"failed to read ",input,"\n");
        write_stderr(msg);
        exit(1);
    }
    if (raw.len as u64)>limit { fail_aot(if native { 4 } else { 1 },"input size exceeds maximum module limit"); }
}

fn main() {
    let start = clock_ns();
    let argv = args();
    if argv.len==3 && argv[1]=="--host-digest" {
        var image: u8[>..]=[];
        if !read_file(argv[2],image) { fail_aot(1,"failed to read linked library"); }
        var digest: u8[>..]=[];
        waot::sidecar_digest(image,digest);
        digest.push('\n');
        write_stdout(digest);
        exit(0);
    }
    let launcher = argv.len > 1 && argv[1] == "--host-publish";
    var idx: i64 = if launcher { 2 } else { 1 };
    if argv.len <= idx {
        write_stdout(AOT_HELP);
        exit(0);
    }
    let is_build = argv[idx] == "build";
    if is_build { idx += 1; }

    var cpu: u8[>..] = [];
    cpu.append("native");
    var pgo = waot::Pgo {};
    var profile_path: u8[>..] = [];
    var profile_data: u8[>..] = [];
    var baseline = false;
    var guards = false;
    var spectre = false;
    var flat = false;
    var rust_name: u8[>..]=[];
    var rt: u8[>..]=[];
    var module_path: u8[>..]=[];
    var c_opt: u8='a';
    var input_path: u8[>..] = [];
    var out_path: u8[>..] = [];
    var cache_dir: u8[>..] = [];
    var backend: u8[>..] = [];
    backend.append("x64");
    var cdylib = false;
    var init_export: u8[>..] = [];

    while idx < argv.len {
        let a = argv[idx];
        if a == "-h" || a == "--help" {
            write_stdout(AOT_HELP);
            exit(0);
        } else if a == "-V" || a == "--version" {
            var vo: u8[>..] = [];
            format(vo, "wtime-aot ", WTIME_AOT_VERSION, "\n");
            write_stdout(vo);
            exit(0);
        } else if a == "-o" {
            if idx + 1 >= argv.len { fail_aot(1, "missing value for -o"); }
            out_path.clear();
            out_path.append(argv[idx + 1]);
            idx += 2;
        } else if a == "--cache" {
            if idx + 1 >= argv.len { fail_aot(1, "missing value for --cache"); }
            cache_dir.clear();
            cache_dir.append(argv[idx + 1]);
            idx += 2;
        } else if a == "--backend" {
            if idx + 1 >= argv.len { fail_aot(1, "missing value for --backend"); }
            backend.clear();
            backend.append(argv[idx + 1]);
            idx += 2;
        } else if a == "--init-export" {
            if idx + 1 >= argv.len || argv[idx + 1].len == 0 { fail_aot(1, "missing --init-export name"); }
            init_export.clear();
            init_export.append(argv[idx + 1]);
            idx += 2;
        } else if a == "--cdylib" || a == "--blot-cdylib" {
            cdylib = true;
            idx += 1;
        } else if a == "--pgo-gen" || a == "--pgo-use" {
            if idx + 1 >= argv.len || argv[idx + 1].len == 0 { fail_aot(2, "missing profile path"); }
            if a == "--pgo-gen" { pgo.path.clear(); pgo.path.append(argv[idx + 1]); }
            else { profile_path.clear(); profile_path.append(argv[idx + 1]); }
            idx += 2;
        } else if a == "--baseline" || a == "--guard-pages" || a == "--spectre-mitigations" || a == "--flat-memory64" {
            if a == "--baseline" { baseline = true; }
            if a == "--guard-pages" { guards = true; }
            if a == "--spectre-mitigations" { spectre = true; }
            if a == "--flat-memory64" { flat = true; }
            idx += 1;
        } else if a == "--jobs" || a == "--time-limit" || a == "--target-cpu" || a == "--c-opt" || a == "--name" || a == "--rt" || a=="--module-path" || a=="--toolchain" {
            if idx + 1 >= argv.len { fail_aot(1, "missing option value"); }
            if a=="--module-path" { module_path.clear(); module_path.append(argv[idx+1]); }
            if a=="--rt" {
                rt.clear();
                let path=argv[idx+1];
                if path.len>0 && path[0]!='/' && env("PWD",rt) && rt.len>0 { rt.push('/'); }
                rt.append(path);
            }
            if a=="--name" { rust_name.clear(); rust_name.append(argv[idx+1]); }
            if a == "--c-opt" {
                let v=argv[idx+1];
                if v=="auto" { c_opt='a'; }
                else if v=="O2" || v=="2" { c_opt='2'; }
                else if v=="O1" || v=="1" { c_opt='1'; }
                else if v=="O0" || v=="0" { c_opt='0'; }
                else { fail_aot(2,"invalid --c-opt (expected auto, O2, O1, or O0)"); }
            }
            if a == "--target-cpu" {
                cpu.clear();
                cpu.append(argv[idx + 1]);
            }
            idx += 2;
        } else if a.len > 0 && a[0] == '-' {
            var msg: u8[>..] = [];
            format(msg, "unknown option ", a);
            fail_aot(1, msg);
        } else {
            if input_path.len == 0 {
                input_path.append(a);
            }
            idx += 1;
        }
    }

    if input_path.len == 0 { fail_aot(1, "missing input .wasm module"); }

    if init_export.len > 0 && (backend != "x64" || !cdylib) {
        fail_aot(1, "--init-export requires --backend x64 --cdylib");
    }
    let native = backend == "x64" || backend == "aarch64";
    if !native && backend != "c" && backend != "rust" {
        fail_aot(1, "backend must be x64, aarch64, c, or rust");
    }
    if backend=="c" && !cdylib { fail_aot(2,"--backend c currently requires --cdylib"); }
    if module_path.len==0 {
        var base: i64=0;
        if is_build {
            for b,i in input_path { if b=='/' { base=i+1; } }
        }
        module_path.append(input_path[base..]);
    }
    if backend=="rust" && spectre {
        fail_aot(2,"--spectre-mitigations requires hardware speculation barriers, which safe Rust cannot emit; use --backend x64, --backend aarch64, or --backend c");
    }
    if guards && (!native || spectre) {
        fail_aot(2, "--guard-pages requires x64 or aarch64 without --spectre-mitigations");
    }
    if pgo.path.len != 0 && profile_path.len != 0 { fail_aot(2, "--pgo-gen and --pgo-use are mutually exclusive"); }
    if (pgo.path.len != 0 || profile_path.len != 0) && (backend != "x64" || cdylib) {
        fail_aot(2, "profiling requires standalone x64");
    }
    if pgo.path.len >= 4096 { fail_aot(2, "profile path too long"); }
    if profile_path.len != 0 {
        if !read_file(profile_path, profile_data) || profile_data.len == 0 || profile_data.len > 16777216 {
            fail_aot(2, "failed to read profile or invalid profile size");
        }
        pgo.mixed = baseline;
    }
    var profile: i32 = 0;
    if backend == "x64" && (is_build || cpu != "native") {
        profile = waot::x64_profile(cpu);
        if profile == 0 { fail_aot(1, "unsupported --target-cpu for --backend x64"); }
    }

    var raw: u8[>..] = [];
    read_module(input_path,native,is_build,launcher,raw);

    if is_build {
        if cache_dir.len == 0 { fail_aot(1, "build requires --cache DIR"); }
        var root: u8[>..]=[];
        if launcher && env("WTIME_CACHE_ROOT",root) {
            cache_dir.clear();
            cache_dir.append(root);
        }
        if !make_dir(cache_dir) { fail_aot(1,"failed to create cache directory"); }
        var key: u8[>..] = [];
        var tag: u8[>..] = [];
        // Native revisions include host view support and the ActiveCall layout.
        let revision = if backend == "x64" { "/15/" }
            else if backend == "aarch64" { "/17/" } else if backend=="c" { "/7/" } else { "/8/" };
        format(tag, WTIME_AOT_VERSION, revision, backend, "/", profile, "/", cdylib,
            "/", guards, "/", spectre, "/", flat, "/", init_export.len, "/", init_export, "/");
        format(tag, pgo.mixed, "/", pgo.path.len, "/", pgo.path, "/", profile_data.len, "/");
        if backend=="c" {
            var toolchain: u8[>..]=[];
            if !launcher || !env("WTIME_C_TOOLCHAIN",toolchain) || toolchain.len==0 {
                fail_aot(1,"C builds require the wtime-aot launcher and a C compiler");
            }
            tag.push(c_opt);
            format(tag,"/",cpu.len,"/",cpu,"/",toolchain.len,"/",toolchain,"/");
        }
        if backend=="rust" {
            var toolchain: u8[>..]=[];
            if !launcher || !env("WTIME_RUST_TOOLCHAIN",toolchain) || toolchain.len==0 {
                fail_aot(1,"Rust builds require the wtime-aot launcher and a Rust compiler");
            }
            format(tag,"/",cpu.len,"/",cpu,"/",toolchain.len,"/",toolchain,"/");
            if !cdylib { format(tag,module_path.len,"/",module_path,"/",rt.len,"/",rt,"/"); }
        }
        tag.append(profile_data);
        tag.append(raw);
        wrt::sha256_hex(tag, key);
        out_path.clear();
        format(out_path, cache_dir, "/", key);
        if !make_dir(out_path) { fail_aot(1,"failed to create cache entry"); }
        out_path.append(if cdylib { "/library.so" } else { "/program" });
        var refresh: u8[>..]=[];
        if !(launcher && env("WTIME_CACHE_REFRESH",refresh)) && waot::cache_hit(out_path) {
            if launcher { write_stdout("hit "); } else { out_path.push('\n'); }
            write_stdout(out_path);
            exit(0);
        }
    } else if out_path.len == 0 {
        fail_aot(1, "missing -o output path");
    }

    let validating = clock_ns();
    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    var m = wdec::Module {};
    let ed = wdec::decode_module(raw, feats, lims, m);
    if !wtype::err_is_ok(ed) {
        var msg: u8[>..] = [];
        wtype::format_error(msg, ed);
        fail_aot(1, msg);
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
    let ev = wval::validate_for_codegen(m, feats, lims);
    if !wtype::err_is_ok(ev) {
        var msg: u8[>..] = [];
        wtype::format_error(msg, ev);
        fail_aot(1, msg);
    }

    let admitting = clock_ns();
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
    if backend == "aarch64" && !cdylib {
        var entry = m.has_start;
        for ex in m.exports {
            if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != "_start" { continue; }
            let idx,_ = wdec::mod_func_type_idx(m,ex.index);
            let ty = m.subtypes[idx];
            if ty.len1 != 0 || ty.len2 > 1 || (ty.len2 == 1 && m.val_types[ty.start2].kind != wtype::ValKind.I32) {
                fail_aot(4,"x64: standalone _start export must have no parameters and return () or (i32)");
            }
            entry = true;
        }
        if !entry { fail_aot(4,"x64: standalone executable requires an exported `_start` function or start section"); }
    }
    if !waot::pgo_prepare(pgo, m, raw, profile_data) { fail_aot(2, "invalid, oversized or mismatched PGO profile"); }
    let emitting = clock_ns();
    var artifact: u8[>..] = [];
    var ce = wtype::err_ok();
    if backend == "x64" {
        ce = waot::compile_x64_elf(m, cdylib, guards, NUMBER_SUPPORT, PROCESS_SUPPORT, pgo, artifact, spectre);
    } else if backend == "aarch64" {
        ce = waot::compile_aarch64_elf(m, cdylib, NUMBER_SUPPORT, PROCESS_SUPPORT, artifact);
    } else if backend == "c" {
        var dir: u8[>..]=[];
        if is_build {
            if !env("WTIME_C_STAGE",dir) || dir.len==0 { fail_aot(1,"missing C staging directory"); }
        } else { dir.append(out_path); }
        ce=waot::compile_c99(m,dir,spectre);
        if !wtype::err_is_ok(ce) {
            if is_build {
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
            var reply: u8[>..]=[];
            reply.append("cc ");
            reply.push(c_opt);
            for b in cpu {
                if !((b>='a' && b<='z') || (b>='A' && b<='Z') || (b>='0' && b<='9') || b=='-' || b=='_' || b=='+') {
                    fail_aot(2,"invalid C --target-cpu");
                }
            }
            format(reply," ",cpu);
            format(reply," ",out_path);
            write_stdout(reply);
        }
        exit(0);
    } else if backend == "rust" {
        var dir: u8[>..]=[];
        if is_build {
            if !env("WTIME_RUST_STAGE",dir) || dir.len==0 { fail_aot(1,"missing Rust staging directory"); }
            rust_name.clear();
            rust_name.append("aot-guest");
        } else { dir.append(out_path); }
        ce=waot::compile_rust(m,cdylib,input_path,rust_name,dir,module_path,rt,flat);
        if !wtype::err_is_ok(ce) {
            if is_build {
                var msg: u8[>..]=[];
                format(msg,"wtime-aot build: ",ce.msg,"\n");
                write_stderr(msg);
                exit(1);
            }
            fail_aot(1,ce.msg);
        }
        if is_build {
            var reply: u8[>..]=[];
            format(reply,"rust ",out_path);
            write_stdout(reply);
        }
        exit(0);
    } else {
        fail_aot(1, "backend must be x64, aarch64, c, or rust");
    }
    if !wtype::err_is_ok(ce) {
        if native && ce.kind == wtype::ErrorKind.Link { fail_aot(4,ce.msg); }
        var msg: u8[>..] = [];
        wtype::format_error(msg, ce);
        fail_aot(2, msg);
    }

    let writing = clock_ns();
    if !waot::publish(out_path, artifact, is_build, launcher && (native || is_build)) {
        var msg: u8[>..] = [];
        format(msg, "failed to write ", out_path);
        fail_aot(1, msg);
    }
    let end = clock_ns();
    var timing: u8[>..] = [];
    if env("WTIME_AOT_TIMINGS", timing) && timing == "1" {
        var report: u8[>..] = [];
        format(report, "wtime-aot: validate=", admitting - validating, "ns admit=", emitting - admitting,
            "ns ssa_opt=n/a regalloc=n/a emit=", writing - emitting, "ns link=included-in-emit write=",
            end - writing, "ns total=", end - start, "ns\n");
        if pgo.mixed {
            format(report, "x64: direct=", m.bodies.len - pgo.hot_count, "/", m.bodies.len,
                " hot=", pgo.hot_count, " fallback=0\n");
        }
        write_stderr(report);
    }
    exit(0);
}
