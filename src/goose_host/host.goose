namespace wgoose;

import std;
import os;
import math;
import binary;
import types.error;
import types.types;
import decode.module;
import runtime.store;
import wasi.preview1;

// Goose host import IDs (compatible with goose-to-wasm direct Wasm32 & Wasm64 modules)
// Upper 16 bits of host_id carry declared parameter count so handlers support
// both Wasm32 packed-i64 slices and Wasm64 (ptr, len) slices cleanly.
let G_PRINT_I64: u32 = 1;
let G_PRINT_U64: u32 = 2;
let G_PRINT_F64: u32 = 3;
let G_PRINT_F32: u32 = 4;
let G_PRINT_BOOL: u32 = 5;
let G_WRITE: u32 = 6;
let G_PRINT_NL: u32 = 7;
let G_ABORT: u32 = 8;
let G_FORMAT_F64: u32 = 9;
let G_FORMAT_F32: u32 = 10;
let G_OS_WRITE_STDOUT: u32 = 11;
let G_OS_WRITE_STDERR: u32 = 12;
let G_OS_FLUSH_STDOUT: u32 = 13;
let G_OS_ARG_COUNT: u32 = 14;
let G_OS_TIME_NS: u32 = 15;
let G_OS_CLOCK_NS: u32 = 16;
let G_OS_RANDOM_U64: u32 = 17;
let G_OS_FILE_EXISTS: u32 = 18;
let G_OS_WRITE_FILE: u32 = 19;
let G_OS_EXIT: u32 = 20;
let G_BENCH_BARRIER: u32 = 21;
let G_SYSTEM: u32 = 22;
let G_F32_FROM_BITS: u32 = 30;
let G_F64_FROM_BITS: u32 = 31;
let G_F32_TO_BITS: u32 = 32;
let G_F64_TO_BITS: u32 = 33;
let G_SQRT: u32 = 34;
let G_SQRTF: u32 = 35;
let G_NOOP_VOID: u32 = 90;
let G_RESOURCE_DIR: u32 = 91;
let G_OS_IS_DIR: u32 = 92;
let G_OS_APPEND_FILE: u32 = 93;

fn goose_bind_module_imports(eng: wrt::Engine&, mod_id: i64, s: wrt::Store&) -> wtype::Error {
    let wasi = wwasi::wasi_register_imports(eng, s);
    if !wtype::err_is_ok(wasi) { return wasi; }
    let me = eng.modules[mod_id];
    for i in me.imports_start..me.imports_start + me.imports_len {
        let imp = eng.pool.imports[i];
        if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc {
            continue;
        }
        let mname = wrt::eng_mod_slice(eng, mod_id, imp.module_span);
        let iname = wrt::eng_mod_slice(eng, mod_id, imp.name_span);
        let _, already = wrt::store_lookup_link(s, mname, iname);
        if already { continue; }

        let st = eng.pool.subtypes[me.subtypes_start + (imp.type_idx as i64)];
        var hid: u32 = 0;
        if mname == "goose" {
            if iname == "write" || iname == "print_str" || iname == "print_bytes" { hid = G_WRITE; }
            else if iname == "print_i64" { hid = G_PRINT_I64; }
            else if iname == "print_u64" { hid = G_PRINT_U64; }
            else if iname == "print_f64" { hid = G_PRINT_F64; }
            else if iname == "print_f32" { hid = G_PRINT_F32; }
            else if iname == "format_f64" { hid = G_FORMAT_F64; }
            else if iname == "format_f32" { hid = G_FORMAT_F32; }
            else if iname == "print_bool" { hid = G_PRINT_BOOL; }
            else if iname == "newline" || iname == "print_newline" || iname == "print_nl" { hid = G_PRINT_NL; }
            else if iname == "abort" { hid = G_ABORT; }
            else if iname == "exit" { hid = G_OS_EXIT; }
        } else if mname == "env" {
            if iname == "gs_os_write_stdout" { hid = G_OS_WRITE_STDOUT; }
            else if iname == "gs_os_write_stderr" { hid = G_OS_WRITE_STDERR; }
            else if iname == "gs_os_flush_stdout" { hid = G_OS_FLUSH_STDOUT; }
            else if iname == "gs_os_arg_count" { hid = G_OS_ARG_COUNT; }
            else if iname == "gs_os_time_ns" { hid = G_OS_TIME_NS; }
            else if iname == "gs_os_clock_ns" || iname == "bench_clock" { hid = G_OS_CLOCK_NS; }
            else if iname == "gs_os_random_u64" { hid = G_OS_RANDOM_U64; }
            else if iname == "gs_os_file_exists" { hid = G_OS_FILE_EXISTS; }
            else if iname == "gs_os_write_file" { hid = G_OS_WRITE_FILE; }
            else if iname == "gs_os_append_file" { hid = G_OS_APPEND_FILE; }
            else if iname == "gs_os_is_dir" { hid = G_OS_IS_DIR; }
            else if iname == "gs_os_resource_dir" { hid = G_RESOURCE_DIR; }
            else if iname == "bench_sink" || iname == "emscripten_notify_memory_growth" { hid = G_NOOP_VOID; }
            else if iname == "bench_barrier" { hid = G_BENCH_BARRIER; }
            else if iname == "system" { hid = G_SYSTEM; }
            else if iname == "gs_f32_from_bits" { hid = G_F32_FROM_BITS; }
            else if iname == "gs_f64_from_bits" { hid = G_F64_FROM_BITS; }
            else if iname == "gs_f32_to_bits" { hid = G_F32_TO_BITS; }
            else if iname == "gs_f64_to_bits" { hid = G_F64_TO_BITS; }
            else if iname == "gs_sqrt" { hid = G_SQRT; }
            else if iname == "gs_sqrtf" { hid = G_SQRTF; }
            else if iname == "exit" || iname == "gs_exit" { hid = G_OS_EXIT; }
        }
        if hid == 0 {
            var msg: u8[>..] = [];
            format(msg, "unsupported direct host import: ", mname, ".", iname);
            return wtype::err_new(wtype::ErrorKind.Link, msg);
        }
        let packed_id: u32 = ((st.len1 as! u32) << 16) | (hid & 0xFFFF);
        let addr, err = wrt::store_create_module_host_func(eng, s, mod_id, imp.type_idx, wrt::HOST_GOOSE, packed_id);
        if !wtype::err_is_ok(err) { return err; }
        wrt::store_define_link(s, mname, iname, wrt::ExternVal { kind: wtype::ExternalKind.Func, addr: addr });
    }
    return wtype::err_ok();
}

fn goose_pop_ptr_len(s: wrt::Store&, maddr: u32, out: u8[>..]&) -> wtype::Error {
    let ln_v = s.stack.pop();
    let ptr_v = s.stack.pop();
    let ln: u64 = if ln_v.kind == wtype::ValKind.I64 { wtype::val_as_u64(ln_v) } else { wtype::val_as_u32(ln_v) };
    let ptr: u64 = if ptr_v.kind == wtype::ValKind.I64 { wtype::val_as_u64(ptr_v) } else { wtype::val_as_u32(ptr_v) };
    return wrt::mem_read_slice(s, maddr, ptr, ln, out);
}

fn goose_pop_slice(s: wrt::Store&, maddr: u32, wide: bool, out: u8[>..]&) -> wtype::Error {
    if wide {
        return goose_pop_ptr_len(s, maddr, out);
    }
    let packed = wtype::val_as_u64(s.stack.pop());
    let ptr: u64 = packed & 0xFFFFFFFF;
    let ln: u64 = packed >> 32;
    return wrt::mem_read_slice(s, maddr, ptr, ln, out);
}

fn goose_pop_addr(s: wrt::Store&) -> u64 {
    let v = s.stack.pop();
    if v.kind == wtype::ValKind.I64 { return wtype::val_as_u64(v); }
    return wtype::val_as_u32(v);
}

fn goose_dispatch(s: wrt::Store&, host_kind: u32, host_id: u32) -> wtype::Error {
    if host_kind == wrt::HOST_WASI {
        return wwasi::wasi_dispatch(s, host_kind, host_id);
    }
    let maddr = s.wasi_memory as! u32;
    let n_params: i64 = (host_id >> 16) as i64;
    let hid: u32 = host_id & 0xFFFF;

    if (hid == G_WRITE || hid == G_ABORT || hid == G_FORMAT_F64 || hid == G_FORMAT_F32 ||
        hid == G_OS_WRITE_STDOUT || hid == G_OS_WRITE_STDERR || hid == G_OS_FILE_EXISTS ||
        hid == G_OS_IS_DIR || hid == G_OS_WRITE_FILE || hid == G_OS_APPEND_FILE) && s.wasi_memory < 0 {
        return wtype::err_new(wtype::ErrorKind.Host, "host memory is unavailable during module initialization");
    }
    if hid == G_PRINT_I64 {
        let v = wtype::val_as_i64(s.stack.pop());
        var out: u8[>..] = [];
        format(out, v);
        write_stdout(out);
        return wtype::err_ok();
    }
    if hid == G_PRINT_U64 {
        let v = wtype::val_as_u64(s.stack.pop());
        var out: u8[>..] = [];
        format(out, v);
        write_stdout(out);
        return wtype::err_ok();
    }
    if hid == G_PRINT_F64 {
        let v = binary::f64_of_bits(wtype::val_as_f64_bits(s.stack.pop()));
        var out: u8[>..] = [];
        format(out, v);
        write_stdout(out);
        return wtype::err_ok();
    }
    if hid == G_PRINT_F32 {
        let v = binary::f32_of_bits(wtype::val_as_f32_bits(s.stack.pop()));
        var out: u8[>..] = [];
        format(out, v as f64);
        write_stdout(out);
        return wtype::err_ok();
    }
    if hid == G_FORMAT_F64 {
        let v = binary::f64_of_bits(wtype::val_as_f64_bits(s.stack.pop()));
        let ptr = goose_pop_addr(s);
        var out: u8[>..] = [];
        format(out, v);
        if out.len > 32 { return wtype::err_new(wtype::ErrorKind.Host, "formatted float exceeds host buffer"); }
        let e = wrt::mem_write_slice(s, maddr, ptr, out);
        if !wtype::err_is_ok(e) { return e; }
        s.stack.push(wtype::val_i32(out.len as! i32));
        return wtype::err_ok();
    }
    if hid == G_FORMAT_F32 {
        let v = binary::f32_of_bits(wtype::val_as_f32_bits(s.stack.pop()));
        let ptr = goose_pop_addr(s);
        var out: u8[>..] = [];
        format(out, v as f64);
        if out.len > 32 { return wtype::err_new(wtype::ErrorKind.Host, "formatted float exceeds host buffer"); }
        let e = wrt::mem_write_slice(s, maddr, ptr, out);
        if !wtype::err_is_ok(e) { return e; }
        s.stack.push(wtype::val_i32(out.len as! i32));
        return wtype::err_ok();
    }
    if hid == G_PRINT_BOOL {
        let v = wtype::val_as_u32(s.stack.pop());
        write_stdout(if v != 0 { "true" } else { "false" });
        return wtype::err_ok();
    }
    if hid == G_WRITE {
        var buf: u8[>..] = [];
        let e = goose_pop_slice(s, maddr, n_params >= 2, buf);
        if !wtype::err_is_ok(e) { return e; }
        write_stdout(buf);
        return wtype::err_ok();
    }
    if hid == G_OS_WRITE_STDOUT {
        var buf: u8[>..] = [];
        let e = goose_pop_slice(s, maddr, n_params >= 2, buf);
        if !wtype::err_is_ok(e) { return e; }
        write_stdout(buf);
        return wtype::err_ok();
    }
    if hid == G_OS_WRITE_STDERR {
        var buf: u8[>..] = [];
        let e = goose_pop_slice(s, maddr, n_params >= 2, buf);
        if !wtype::err_is_ok(e) { return e; }
        write_stderr(buf);
        return wtype::err_ok();
    }
    if hid == G_PRINT_NL {
        write_stdout("\n");
        return wtype::err_ok();
    }
    if hid == G_OS_FLUSH_STDOUT {
        flush_stdout();
        return wtype::err_ok();
    }
    if hid == G_ABORT {
        var line: i64 = 0;
        var has_line = false;
        if n_params >= 3 {
            let lv = s.stack.pop();
            line = if lv.kind == wtype::ValKind.I64 { wtype::val_as_i64(lv) } else { wtype::val_as_i32(lv) as i64 };
            has_line = true;
        }
        var buf: u8[>..] = [];
        if n_params >= 2 {
            let _ = goose_pop_ptr_len(s, maddr, buf);
        } else if n_params == 1 {
            let _ = s.stack.pop();
        }
        var msg: u8[>..] = [];
        if buf.len > 0 {
            msg.append("goose runtime error: ");
            msg.append(buf);
            if has_line {
                format(msg, " (line ", line, ")");
            }
        } else {
            msg.append("goose abort");
        }
        return wtype::err_new(wtype::ErrorKind.Host, msg);
    }
    if hid == G_OS_EXIT {
        let v = s.stack.pop();
        let code: i32 = if v.kind == wtype::ValKind.I64 { wtype::val_as_i64(v) as! i32 } else { wtype::val_as_i32(v) };
        s.wasi_exited = true;
        s.wasi_exit_code = code;
        return wtype::err_ok();
    }
    if hid == G_OS_ARG_COUNT {
        s.stack.push(wtype::val_i64(s.host_args_starts.len));
        return wtype::err_ok();
    }
    if hid == G_OS_TIME_NS {
        s.stack.push(wtype::val_i64(time_ns()));
        return wtype::err_ok();
    }
    if hid == G_OS_CLOCK_NS {
        s.stack.push(wtype::val_i64(clock_ns()));
        return wtype::err_ok();
    }
    if hid == G_OS_RANDOM_U64 {
        s.stack.push(wtype::val_u64(random_seed()));
        return wtype::err_ok();
    }
    if hid == G_OS_FILE_EXISTS || hid == G_OS_IS_DIR {
        var path: u8[>..] = [];
        let e = goose_pop_slice(s, maddr, n_params >= 2, path);
        if !wtype::err_is_ok(e) { return e; }
        let exists = if hid == G_OS_IS_DIR { is_dir(path) } else { file_exists(path) };
        s.stack.push(wtype::val_u32(if exists { 1 } else { 0 }));
        return wtype::err_ok();
    }
    if hid == G_OS_WRITE_FILE || hid == G_OS_APPEND_FILE {
        let wide = n_params >= 4;
        var data: u8[>..] = [];
        let e1 = goose_pop_slice(s, maddr, wide, data);
        if !wtype::err_is_ok(e1) { return e1; }
        var path: u8[>..] = [];
        let e2 = goose_pop_slice(s, maddr, wide, path);
        if !wtype::err_is_ok(e2) { return e2; }
        let ok = if hid == G_OS_APPEND_FILE { append_file(path, data) } else { write_file(path, data) };
        s.stack.push(wtype::val_u32(if ok { 1 } else { 0 }));
        return wtype::err_ok();
    }
    if hid == G_BENCH_BARRIER {
        // Identity pass-through on top-of-stack value
        return wtype::err_ok();
    }
    if hid == G_SYSTEM {
        for _ in 0..n_params { let _ = s.stack.pop(); }
        s.stack.push(wtype::val_i32(-1));
        return wtype::err_ok();
    }
    if hid == G_F32_FROM_BITS {
        let b = wtype::val_as_u32(s.stack.pop());
        s.stack.push(wtype::val_f32_bits(b));
        return wtype::err_ok();
    }
    if hid == G_F64_FROM_BITS {
        let b = wtype::val_as_u64(s.stack.pop());
        s.stack.push(wtype::val_f64_bits(b));
        return wtype::err_ok();
    }
    if hid == G_F32_TO_BITS {
        let b = wtype::val_as_f32_bits(s.stack.pop());
        s.stack.push(wtype::val_u32(b));
        return wtype::err_ok();
    }
    if hid == G_F64_TO_BITS {
        let b = wtype::val_as_f64_bits(s.stack.pop());
        s.stack.push(wtype::val_u64(b));
        return wtype::err_ok();
    }
    if hid == G_SQRT {
        let f = binary::f64_of_bits(wtype::val_as_f64_bits(s.stack.pop()));
        s.stack.push(wtype::val_f64_bits(binary::bits_of_f64(sqrt(f))));
        return wtype::err_ok();
    }
    if hid == G_SQRTF {
        let f = binary::f32_of_bits(wtype::val_as_f32_bits(s.stack.pop()));
        s.stack.push(wtype::val_f32_bits(binary::bits_of_f32(sqrt(f))));
        return wtype::err_ok();
    }
    if hid == G_NOOP_VOID || hid == G_RESOURCE_DIR {
        for _ in 0..n_params { let _ = s.stack.pop(); }
        if hid == G_RESOURCE_DIR { s.stack.push(wtype::val_i32(0)); }
        return wtype::err_ok();
    }
    return wtype::err_new(wtype::ErrorKind.Host, "unknown Goose host function");
}
