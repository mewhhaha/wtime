// Process-isolated JSON adapter for the development checks. Its limits
// match wtime-probe from v0.15.0, independently of the CLI defaults.
import std;
import os;
import json;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.backtrace;

fn probe_error(out: u8[>..]&, e: wtype::Error, trace: const u8[:]) {
    let status = match e.kind {
        Decode => "malformed",
        Validation => "invalid",
        DisabledFeature => "unsupported",
        ResourceLimit => "resource-limit",
        Link => "link-error",
        Trap => "trap",
        Host => "host-error",
        None => "host-error",
    };
    var message: u8[>..] = [];
    wtype::format_error(message, e);
    message.append(trace);
    format(out, ",\"status\":\"", status, "\",\"message\":");
    json::format_string(out, message);
    out.append(",\"trap\":");
    if e.trap_code == wtype::TrapCode.None { out.append("null"); }
    else {
        var code: u8[>..] = [];
        format(code, e.trap_code);
        json::format_string(out, code[find(code, ".") + 1..]);
    }
}

fn probe_host_error(out: u8[>..]&, msg: const u8[:]) {
    probe_error(out, wtype::err_new(wtype::ErrorKind.Host, msg), "");
}

// Convert the four little-endian 32-bit limbs to unsigned decimal without
// rounding through a float. Each remainder fits in one decimal digit.
fn append_v128(out: u8[>..]&, v: wtype::Value) {
    var words: u32[4] = [v.lo as! u32, (v.lo >> 32) as! u32, v.hi as! u32, (v.hi >> 32) as! u32];
    var digits: u8[>..] = [];
    var n: i64 = 4;
    while n > 0 {
        var carry: u64 = 0;
        var i = n;
        while i > 0 {
            i -= 1;
            let x = (carry << 32) | (words[i] as u64);
            words[i] = (x / 10) as! u32;
            carry = x % 10;
        }
        digits.push('0' + (carry as u8));
        while n > 0 && words[n - 1] == 0 { n -= 1; }
    }
    while digits.len > 0 { out.push(digits.pop()); }
}

fn probe_value(out: u8[>..]&, v: wtype::Value) {
    let ty = match v.kind {
        I32 => "i32", I64 => "i64", F32 => "f32", F64 => "f64",
        V128 => "v128", Ref => "ref",
    };
    format(out, "{\"type\":\"", ty, "\",\"bits\":\"");
    if v.kind == wtype::ValKind.V128 { append_v128(out, v); }
    else if v.kind == wtype::ValKind.Ref {
        out.append(if v.ref_val.kind == wtype::RefKind.Null { "null" } else { "nonnull" });
    } else { format(out, v.lo); }
    out.append("\"}");
}

fn probe_module(out: u8[>..]&, profile: const u8[:], path: const u8[:], invoke: bool, names: const u8[:]) {
    var cfg = wtype::config_default();
    if profile == "mvp" { cfg.features = wtype::features_mvp(); }
    else if profile == "stable-core" { cfg.features = wtype::features_stable_core(); }
    else if profile != "all-phase3-core" { probe_host_error(out, "unknown profile"); return; }
    cfg.limits = wtype::ResourceLimits {
        max_module_bytes: 1048576,
        max_types: 4096,
        max_functions: 4096,
        max_globals: 4096,
        max_locals: 4096,
        max_stack_height: 8192,
        max_call_depth: 128,
        max_memory_pages: 64,
        max_table_elements: 4096,
        max_type_work: 100000,
        max_rec_group_size: 512,
        max_instructions: 100000,
        has_fuel: true,
        fuel: 100000,
        ..
    };
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let init = wrt::engine_init(eng, cfg);
    if !wtype::err_is_ok(init) { probe_error(out, init, ""); return; }
    var raw: u8[>..] = [];
    if !read_file(path, raw) {
        if is_dir(path) { probe_host_error(out, "Is a directory (os error 21)"); }
        else if !file_exists(path) { probe_host_error(out, "No such file or directory (os error 2)"); }
        else { probe_host_error(out, "failed to read file"); }
        return;
    }
    let mid, ec = wrt::engine_compile_single(eng, raw);
    if !wtype::err_is_ok(ec) { probe_error(out, ec, ""); return; }
    if !invoke { out.append(",\"status\":\"valid\""); return; }

    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let inst, ei = wrt::instantiate_module(eng, s, mid);
    var trace: u8[>..] = [];
    if !wtype::err_is_ok(ei) {
        if ei.kind == wtype::ErrorKind.Trap { wrt::format_backtrace(eng, s, trace); }
        probe_error(out, ei, trace);
        return;
    }
    var values: u8[>..] = [];
    let empty: wtype::Value[>..] = [];
    var start: i64 = 0;
    for end in 0..names.len + 1 {
        if end < names.len && names[end] != ',' { continue; }
        let name = names[start..end];
        let f, found = wrt::store_instance_export(s, inst, name);
        if !found { probe_error(out, wtype::err_new(wtype::ErrorKind.Link, "unknown export"), ""); return; }
        if f.kind != wtype::ExternalKind.Func { probe_host_error(out, "export is not a function"); return; }
        s.fuel_remaining = s.limits.fuel;
        let r = wrt::invoke_func(eng, s, f.addr, empty);
        if r.kind == wrt::OutcomeKind.Error {
            if r.err.kind == wtype::ErrorKind.Trap { wrt::format_backtrace(eng, s, trace); }
            probe_error(out, r.err, trace);
            return;
        }
        if r.kind == wrt::OutcomeKind.Exception { out.append(",\"status\":\"exception\""); return; }
        if r.kind == wrt::OutcomeKind.Suspended { out.append(",\"status\":\"suspended\""); return; }
        if r.kind != wrt::OutcomeKind.Returned { probe_host_error(out, "unexpected worker pause"); return; }
        if start > 0 { values.push(','); }
        values.append("{\"name\":");
        json::format_string(values, name);
        values.append(",\"values\":[");
        for i in r.results_len {
            if i > 0 { values.push(','); }
            probe_value(values, s.last_results[r.results_start + i]);
        }
        values.append("]}");
        start = end + 1;
    }
    format(out, ",\"status\":\"returned\",\"results\":[", values, "]");
}

fn main() {
    let argv = args();
    var n = argv.len;
    var mode: const u8[:] = "decoded";
    if n >= 3 && argv[n - 2] == "--mode" {
        mode = argv[n - 1];
        n -= 2;
    }
    var out: u8[>..] = [];
    out.append("{\"execution_mode\":");
    json::format_string(out, mode);
    // Keep historical request labels in reports. All metered invocations
    // use the Store's source interpreter.
    if mode != "decoded" && mode != "portable" && mode != "reference" && mode != "compact" {
        probe_host_error(out, "unknown execution mode");
    } else if n < 2 { probe_host_error(out, "missing profile"); }
    else if n < 3 { probe_host_error(out, "missing input"); }
    else { probe_module(out, argv[1], argv[2], n >= 4, if n >= 4 { argv[3] } else { "" }); }
    out.append("}\n");
    write_stdout(out);
}
