namespace waot;

import std;
import types.types;
import decode.module;
import aot.options;
import aot.x64_codegen;
import aot.x64_process;
import aot.host_module;
import aot.number_imports;

fn host_integer(kind: wtype::ValKind) -> bool {
    return kind == wtype::ValKind.I32 || kind == wtype::ValKind.I64;
}

fn host_float(kind: wtype::ValKind) -> bool {
    return kind == wtype::ValKind.F32 || kind == wtype::ValKind.F64;
}

// Both native targets admit the same standalone host signatures. Integer
// slots may be either width, including in otherwise mixed signatures.
fn standalone_signature(m: const wdec::Module&, imp: wdec::ImportRec) -> bool {
    let group = wdec::mod_slice(m,imp.module_span);
    let name = wdec::mod_slice(m,imp.name_span);
    let ty = m.subtypes[imp.type_idx];
    let n = ty.len1;
    let r = ty.len2;
    if r > 1 || n > 5 { return false; }
    var ints = true;
    for i in n {
        if !host_integer(m.val_types[ty.start1+i].kind) { ints = false; break; }
    }
    let integer_result = r == 1 && host_integer(m.val_types[ty.start2].kind);
    if group == "wasi_snapshot_preview1" {
        if !ints { return false; }
        if name == "proc_exit" { return n == 1 && r == 0; }
        if !integer_result { return false; }
        if name == "fd_read" || name == "fd_write" || name == "fd_seek" { return n == 4; }
        if name == "fd_close" { return n == 1; }
        if name == "clock_time_get" { return n == 3; }
        return n == 2 && (name == "args_sizes_get" || name == "args_get" ||
                          name == "environ_sizes_get" || name == "environ_get");
    }
    if group == "goose" {
        if name == "format_f32" || name == "format_f64" {
            return n == 2 && integer_result && host_integer(m.val_types[ty.start1].kind) &&
                   host_float(m.val_types[ty.start1+1].kind);
        }
        if r != 0 { return false; }
        if name == "print_f32" || name == "print_f64" {
            return n == 1 && host_float(m.val_types[ty.start1].kind);
        }
        if !ints { return false; }
        if name == "write" { return n == 2; }
        if name == "abort" { return n == 3; }
        if name == "newline" { return n == 0; }
        return n == 1 && (name == "print_i64" || name == "print_u64" || name == "print_bool" || name == "exit");
    }
    if group != "env" { return false; }
    if name == "frexp" || name == "ldexp" { return scale_signature(m,imp); }
    if name == "gs_f64_digits" {
        if (n != 3 && n != 4) || !integer_result || m.val_types[ty.start1].kind != wtype::ValKind.F64 { return false; }
        for i in 1..n { if !host_integer(m.val_types[ty.start1+i].kind) { return false; } }
        return true;
    }
    if name == "bench_input_f64" { return n == 0 && r == 1 && host_float(m.val_types[ty.start2].kind); }
    if name == "bench_barrier" {
        return n == 1 && r == 1 && (ints || host_float(m.val_types[ty.start1].kind)) &&
               m.val_types[ty.start1].kind == m.val_types[ty.start2].kind;
    }
    if name == "bench_sink" || name == "gs_os_flush_stdout" || name == "emscripten_notify_memory_growth" {
        return r == 0 && n <= 1 && (ints || host_float(m.val_types[ty.start1].kind));
    }
    if !ints { return false; }
    if name == "gs_os_write_stdout" || name == "gs_os_write_stderr" {
        let wide = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
        return (n == 2 || (n == 1 && !wide)) && (r == 0 || integer_result);
    }
    if name == "gs_os_arg" { return n == 2 && r == 0; }
    if name == "gs_os_read_stdin" || name == "gs_os_sleep_ms" { return n == 1 && r == 0; }
    if !integer_result { return false; }
    if name == "gs_os_clock_ns" || name == "gs_os_time_ns" || name == "gs_os_arg_count" ||
       name == "gs_os_random_u64" || name == "gs_trim_memory" || name == "bench_clock" || name == "bench_input" {
        return n == 0;
    }
    if name == "gs_os_resource_dir" || name == "gs_os_read_line" { return n <= 1; }
    if name == "gs_os_read_stdin_max" || name == "getcwd" { return n == 2; }
    if name == "gs_os_file_exists" || name == "gs_os_is_dir" || name == "gs_os_make_dir" ||
       name == "gs_os_remove_file" || name == "gs_os_remove_dir" || name == "gs_os_random_bytes" {
        return n == 1 || n == 2;
    }
    if name == "gs_os_read_file" || name == "gs_os_list_dir" || name == "gs_os_getenv" || name == "gs_find_any" {
        return n == 2 || n == 3;
    }
    if name == "gs_os_write_file" || name == "gs_os_write_file_atomic" || name == "gs_os_append_file" ||
       name == "gs_os_rename_file" || name == "gs_os_realpath" { return n == 2 || n == 4; }
    if name == "gs_os_is_terminal" { return n == 1; }
    if name == "wt_snapshot" || name == "wt_snapshot_light" { return integer_result && (n == 1 || n == 2); }
    if name == "wt_lanes_open" || name == "wt_lanes_settle" || name == "wt_lanes_renew" || name == "wt_lanes_enter" || name == "wt_lanes_save" { return integer_result && n == 1; }
    if name == "wt_fork" || name == "wt_fork_detach" || name == "wt_lanes_close" || name == "wt_processors" { return integer_result && n == 0; }
    if name == "wt_memory_share" || name == "wt_lanes_fill" || name == "wt_lanes_grow" { return integer_result && n == 3; }
    if name == "wt_word_cas" || name == "wt_lanes_warm" { return integer_result && n == 4; }
    if name == "wt_fork_send" { return integer_result && (n == 2 || n == 3); }
    if name == "wt_fork_receive" { return integer_result && n == 3; }
    if name == "wt_fork_wait" || name == "wt_fork_poll" { return integer_result && n == 1; }
    if name == "wt_stat_all" { return integer_result && (n == 4 || n == 5); }
    if name == "wt_list_kinds" { return integer_result && (n == 3 || n == 4); }
    if name == "wt_path_kind" { return integer_result && (n == 1 || n == 2); }
    if name == "wt_stat" { return integer_result && (n == 2 || n == 3); }
    if name == "gs_find_pair" { return n == 4 || n == 5; }
    return name == "system" && n <= 2;
}

fn host_declares(m: const wdec::Module&, imp: wdec::ImportRec) -> bool {
    var lib = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    let decoded = wdec::decode_module(HOST_MODULE,features,limits,lib);
    if !wtype::err_is_ok(decoded) { return false; }
    for ex in lib.exports {
        if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(lib,ex.name) == wdec::mod_slice(m,imp.name_span) {
            return host_types_match(m,imp,lib,ex.index);
        }
    }
    return false;
}

fn check_standalone_imports(o: const Options&, m: const wdec::Module&, support: const u8[:]) {
    var private_linker = false;
    for imp in m.imports {
        let known = standalone_signature(m,imp);
        if known && (o.backend == "x64" || !x64_only_import(wdec::mod_slice(m,imp.name_span))) { continue; }
        let group = wdec::mod_slice(m,imp.module_span);
        let name = wdec::mod_slice(m,imp.name_span);
        let hosted = group == "env" && host_import(name);
        if hosted && host_declares(m,imp) { continue; }
        // Only the build-time linker includes the runner's additional imports.
        if group == "env" && !hosted && process_import(name) {
            if !private_linker { private_linker = supports_memory_workers(support); }
            if private_linker { continue; }
        }
        var msg: u8[>..] = [];
        msg.append("x64: standalone executable import ");
        option_quote(msg,group);
        msg.append("::");
        option_quote(msg,name);
        msg.append(" (");
        signature_text(msg,m,m.subtypes[imp.type_idx]);
        msg.append(if hosted { ") differs from the --host module's function" } else { ") is not supported" });
        option_error(o.build,4,msg);
    }
}
