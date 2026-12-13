import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.elf;
import aot.x64_codegen;
import aot.a64_codegen;
import aot.c_codegen;
import aot.rust_codegen;

let WTIME_AOT_VERSION: const u8[:] = "0.15.0-goose";

let AOT_HELP: const u8[:] =
    "usage: wtime-aot module.wasm -o out [--backend x64|aarch64|c|rust] [--cdylib]\n       wtime-aot build module.wasm --cache DIR [--backend x64|aarch64|c|rust] [--cdylib]\n\nOptimization is automatic. --baseline is accepted for compatibility.\n";

fn fail_aot(code: i32, msg: const u8[:]) {
    var out: u8[>..] = [];
    format(out, "wtime-aot: ", msg, "\n");
    write_stderr(out);
    exit(code);
}

fn content_hash_hex(data: const u8[:], tag: const u8[:], out: u8[>..]&) {
    var h1: u64 = 0xCBF29CE484222325;
    var h2: u64 = 0x100000001B3;
    for b in tag {
        h1 = (h1 ^ b) * 0x100000001B3;
        h2 = (h2 ^ b) * 0x9E3779B185EBCA87;
    }
    for b in data {
        h1 = (h1 ^ b) * 0x100000001B3;
        h2 = (h2 ^ b) * 0x9E3779B185EBCA87;
    }
    wtype::append_hex_padded(out, h1, 16);
    wtype::append_hex_padded(out, h2, 16);
}

fn main() {
    let argv = args();
    if argv.len <= 1 {
        write_stdout(AOT_HELP);
        exit(0);
    }

    var is_build = false;
    var idx: i64 = 1;
    if argv[1] == "build" {
        is_build = true;
        idx = 2;
    }

    var input_path: u8[>..] = [];
    var out_path: u8[>..] = [];
    var cache_dir: u8[>..] = [];
    var backend: u8[>..] = [];
    backend.append("x64");
    var cdylib = false;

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
        } else if a == "--cdylib" || a == "--blot-cdylib" {
            cdylib = true;
            idx += 1;
        } else if a == "--baseline" || a == "--guard-pages" || a == "--spectre-mitigations" || a == "--flat-memory64" {
            idx += 1;
        } else if a == "--jobs" || a == "--time-limit" || a == "--target-cpu" || a == "--c-opt" || a == "--name" {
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

    var raw: u8[>..] = [];
    if !read_file(input_path, raw) {
        var msg: u8[>..] = [];
        format(msg, "failed to read ", input_path);
        fail_aot(1, msg);
    }

    if is_build {
        if cache_dir.len == 0 { fail_aot(1, "build requires --cache DIR"); }
        let _ = make_dir(cache_dir);
        var key: u8[>..] = [];
        var tag: u8[>..] = [];
        format(tag, backend, if cdylib { "-cdylib" } else { "-exec" });
        content_hash_hex(raw, tag, key);
        out_path.clear();
        format(out_path, cache_dir, "/", key);
        if cdylib { out_path.append(".so"); }
        else if backend == "c" { out_path.append(".c"); }
        else if backend == "rust" { out_path.append(".rs"); }
        if file_exists(out_path) {
            out_path.push('\n');
            write_stdout(out_path);
            exit(0);
        }
    } else if out_path.len == 0 {
        fail_aot(1, "missing -o output path");
    }

    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    var m = wdec::Module {};
    let ed = wdec::decode_module(raw, feats, lims, m);
    if !wtype::err_is_ok(ed) {
        var msg: u8[>..] = [];
        wtype::format_error(msg, ed);
        fail_aot(2, msg);
    }
    let ev = wval::validate_module(m, feats, lims);
    if !wtype::err_is_ok(ev) {
        var msg: u8[>..] = [];
        wtype::format_error(msg, ev);
        fail_aot(2, msg);
    }

    var artifact: u8[>..] = [];
    var ce = wtype::err_ok();
    if backend == "x64" {
        ce = waot::compile_x64_elf(m, cdylib, artifact);
    } else if backend == "aarch64" {
        ce = waot::compile_aarch64_elf(m, cdylib, artifact);
    } else if backend == "c" {
        ce = waot::compile_c99(m, cdylib, artifact);
    } else if backend == "rust" {
        ce = waot::compile_rust(m, cdylib, artifact);
    } else {
        fail_aot(1, "backend must be x64, aarch64, c, or rust");
    }
    if !wtype::err_is_ok(ce) {
        var msg: u8[>..] = [];
        wtype::format_error(msg, ce);
        fail_aot(2, msg);
    }

    if !write_file(out_path, artifact) {
        var msg: u8[>..] = [];
        format(msg, "failed to write ", out_path);
        fail_aot(1, msg);
    }
    if is_build {
        out_path.push('\n');
        write_stdout(out_path);
    }
    exit(0);
}
