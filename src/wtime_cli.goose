import std;
import os;
import wasi.cli_io;
import conformance.literals;
import types.error;
import types.parallel;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import validate.streaming;
import runtime.store;
import runtime.canonical;
import runtime.exec;
import runtime.backtrace;

let WTIME_VERSION: const u8[:] = "0.15.0";

let HELP_TEXT: const u8[:] =
    "wtime-cli [--profile mvp|stable-core|all-phase3-core|untrusted-worker] [--fuel N] [--] <COMMAND> MODULE.wasm [ARGS...]\n\nCommands:\n  check   MODULE.wasm                      Validate a binary WebAssembly module.\n  exports MODULE.wasm                      List declared exports (metadata-only; does not instantiate).\n  hints   MODULE.wasm                      Inspect branch-hinting custom metadata.\n  run     MODULE.wasm EXPORT [TYPE:VAL...] Instantiate and invoke an exported function.\n\nOptions:\n  --profile PROFILE  Feature profile: mvp, stable-core (default), all-phase3-core, or untrusted-worker.\n  --fuel N           Instruction fuel budget (overrides profile default).\n  -h, --help         Print this help message.\n  -V, --version      Print version information.\n\nExit codes:\n  0  Success\n  1  CLI usage, I/O, or host/link error\n  2  Malformed, invalid, unsupported, or disabled-feature module\n  3  Guest trap\n  4  Uncaught guest exception or suspension\n  5  Resource limit or cancellation\n";

fn fail_cli(code: i32, msg: const u8[:]) {
    var out: u8[>..] = [];
    format(out, "wtime-cli: ", msg, "\n");
    write_stderr(out);
    exit(code);
}

fn cli_os_error(msg: u8[>..]&, rc: i64) {
    if rc == -1 { msg.append("Operation not permitted"); }
    else if rc == -2 { msg.append("No such file or directory"); }
    else if rc == -5 { msg.append("Input/output error"); }
    else if rc == -9 { msg.append("Bad file descriptor"); }
    else if rc == -12 { msg.append("Cannot allocate memory"); }
    else if rc == -13 { msg.append("Permission denied"); }
    else if rc == -20 { msg.append("Not a directory"); }
    else if rc == -21 { msg.append("Is a directory"); }
    else if rc == -22 { msg.append("Invalid argument"); }
    else if rc == -24 { msg.append("Too many open files"); }
    else if rc == -28 { msg.append("No space left on device"); }
    else if rc == -36 { msg.append("File name too long"); }
    else if rc == -40 { msg.append("Too many levels of symbolic links"); }
    else { msg.append("I/O error"); }
    format(msg," (os error ",-rc,")");
}

fn cli_output(data: const u8[:]) {
    let rc = wwasi::cli_write(data);
    if rc == -32 { exit(0); }
    if rc < 0 {
        var msg: u8[>..] = [];
        format(msg,"failed to write stdout: ");
        cli_os_error(msg,rc);
        fail_cli(1,msg);
    }
}

fn fail_wtime(e: wtype::Error) {
    var out: u8[>..] = [];
    out.append("wtime-cli: ");
    wtype::format_error(out, e);
    out.push('\n');
    write_stderr(out);
    exit(wtype::cli_exit_code(e.kind));
}

// CLI numbers allow a leading decimal point, signed infinity and NaN.
// WAT also accepts hex, digit separators and NaN payloads, which must
// stay confined to the text-format reader.
fn parse_cli_value(s: const u8[:]) -> wtype::Value, bool {
    var colon: i64 = -1;
    for i in s.len {
        if s[i] == ':' { colon = i; break; }
    }
    var kind: const u8[:] = "i32";
    var data: const u8[:] = s;
    if colon >= 0 {
        kind = s[..colon];
        data = s[colon + 1..];
    }
    if kind == "i32" {
        let v, ok = parse_int(data);
        if !ok || v < -2147483648 || v > 2147483647 { return wtype::Value {}, false; }
        return wtype::val_i32(v as! i32), true;
    }
    if kind == "i64" {
        let v, ok = parse_int(data);
        if !ok { return wtype::Value {}, false; }
        return wtype::val_i64(v), true;
    }
    if kind == "f32" {
        let v, ok = wconf::parse_decimal_float(data, 23, 127);
        return wtype::val_f32_bits(v as! u32), ok;
    }
    if kind == "f64" {
        let v, ok = wconf::parse_decimal_float(data, 52, 1023);
        return wtype::val_f64_bits(v), ok;
    }
    return wtype::Value {}, false;
}

fn fail_invocation(eng: const wrt::Engine&, store: const wrt::Store&, e: wtype::Error) {
    var msg: u8[>..] = [];
    wtype::format_error(msg, e);
    if e.kind == wtype::ErrorKind.Trap { wrt::format_backtrace(eng, store, msg); }
    fail_cli(wtype::cli_exit_code(e.kind), msg);
}

fn print_result(out: u8[>..]&, s: const wrt::Store&, v: wtype::Value, debug: bool) {
    var val = v;
    if v.kind == wtype::ValKind.Ref && v.ref_val.kind == wtype::RefKind.Cont {
        // The Rust CLI prints continuations as their underlying GC handles.
        val.ref_val.idx = s.conts[v.ref_val.idx].gc_slot;
        val.ref_val.gen = s.gc_objs[val.ref_val.idx].gen;
    }
    wtype::format_value(out, val, debug);
}

fn main() {
    if wtype::dispatch_ordered_worker(wval::validation_worker) { return; }
    let argv = args();
    if argv.len <= 1 {
        cli_output(HELP_TEXT);
        exit(0);
    }

    var cfg = wtype::config_default();
    var has_explicit_fuel = false;
    var explicit_fuel: u64 = 0;
    var pos_indices: i64[>..] = [];
    var idx: i64 = 1;
    var after_sep = false;

    while idx < argv.len {
        let a = argv[idx];
        if !after_sep && a == "--" {
            after_sep = true;
            idx += 1;
            continue;
        }
        if !after_sep && (a == "-h" || a == "--help") {
            cli_output(HELP_TEXT);
            exit(0);
        }
        if !after_sep && (a == "-V" || a == "--version") {
            var vout: u8[>..] = [];
            format(vout, "wtime-cli ", WTIME_VERSION, "\n");
            cli_output(vout);
            exit(0);
        }
        if !after_sep && pos_indices.len == 0 && a.len > 0 && a[0] == '-' {
            if a == "--profile" {
                if idx + 1 >= argv.len { fail_cli(1, "missing value for --profile"); }
                let prof = argv[idx + 1];
                if prof == "mvp" { cfg.features = wtype::features_mvp(); }
                else if prof == "stable-core" { cfg.features = wtype::features_stable_core(); }
                else if prof == "all-phase3-core" { cfg.features = wtype::features_all_phase3_core(); }
                else if prof == "untrusted-worker" { cfg = wtype::config_untrusted_worker(); }
                else {
                    var msg: u8[>..] = [];
                    format(msg, "unknown profile ", prof);
                    fail_cli(1, msg);
                }
                idx += 2;
                continue;
            }
            if a == "--fuel" {
                if idx + 1 >= argv.len { fail_cli(1, "missing value for --fuel"); }
                let fv, ok = parse_uint(argv[idx + 1]);
                if !ok { fail_cli(1, "invalid fuel budget"); }
                has_explicit_fuel = true;
                explicit_fuel = fv;
                idx += 2;
                continue;
            }
            var msg: u8[>..] = [];
            format(msg, "unknown option ", a);
            fail_cli(1, msg);
        }
        pos_indices.push(idx);
        idx += 1;
    }

    if has_explicit_fuel {
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = explicit_fuel;
    }

    if pos_indices.len < 2 {
        fail_cli(1, "expected command and module path; see --help");
    }

    let cmd = argv[pos_indices[0]];
    if cmd != "check" && cmd != "exports" && cmd != "hints" && cmd != "run" {
        var msg: u8[>..] = [];
        format(msg, "unknown command ", cmd);
        fail_cli(1, msg);
    }
    let path = argv[pos_indices[1]];

    if cmd != "run" && pos_indices.len > 2 {
        var msg: u8[>..] = [];
        format(msg, "unexpected argument to ", cmd);
        fail_cli(1, msg);
    }

    var export_name: const u8[:] = "";
    var run_args: wtype::Value[>..] = [];
    if cmd == "run" {
        if pos_indices.len < 3 { fail_cli(1, "run requires an export name"); }
        export_name = argv[pos_indices[2]];
        for pi in 3..pos_indices.len {
            let v, ok = parse_cli_value(argv[pos_indices[pi]]);
            if !ok {
                var msg: u8[>..] = [];
                let arg = argv[pos_indices[pi]];
                let colon = find(arg, ":");
                let ty = if colon < 0 { "i32" } else { arg[..colon] };
                if ty == "i32" || ty == "i64" || ty == "f32" || ty == "f64" {
                    format(msg, "invalid ", ty, " argument");
                } else {
                    format(msg, "unknown value type ", ty);
                }
                fail_cli(1, msg);
            }
            run_args.push(v);
        }
    }

    var raw: u8[>..] = [];
    let read = wwasi::cli_input(path,cfg.limits.max_module_bytes,raw);
    if read < 0 && read != -27 {
        var msg: u8[>..] = [];
        format(msg,path,": ");
        cli_os_error(msg,read);
        fail_cli(1, msg);
    }
    if read == -27 || raw.len > cfg.limits.max_module_bytes {
        var msg: u8[>..] = [];
        format(msg, "ResourceLimit: module exceeds max_module_bytes (", cfg.limits.max_module_bytes, ")");
        fail_cli(5, msg);
    }

    // Metadata-only commands: fast streaming validate for check/exports, full decode for hints
    if cmd == "check" || cmd == "exports" || cmd == "hints" {
        var m = wdec::Module {};
        if cmd == "hints" {
            let ed = wdec::decode_module(raw, cfg.features, cfg.limits, m);
            if !wtype::err_is_ok(ed) { fail_wtime(ed); }
            let ev = wval::validate_decoded_input(m, cfg.features, cfg.limits);
            if !wtype::err_is_ok(ev) { fail_wtime(ev); }
        } else {
            let ev = wval::validate_module_streaming(raw, cfg.features, cfg.limits, m);
            if !wtype::err_is_ok(ev) { fail_wtime(ev); }
        }

        // Engine::compile also enforces canonical type budgets for
        // metadata-only requests, without retaining function bodies here.
        if !wrt::module_types_fit_simple(m, cfg.limits) {
            var metadata = wrt::Engine { config: cfg, pool: m, .. };
            let ec = wrt::intern_module_types(metadata, m);
            if !wtype::err_is_ok(ec) { fail_wtime(ec); }
        }

        if cmd == "check" {
            cli_output("valid\n");
            exit(0);
        }
        if cmd == "hints" {
            var bh = wdec::BranchHints {};
            wdec::inspect_branch_hints(m, bh);
            var out: u8[>..] = [];
            for h in bh.hints {
                let lk: const u8[:] = if h.likely { "Likely" } else { "Unlikely" };
                format(out, "function=", h.function, " offset=", h.instruction_offset, " ", lk, "\n");
            }
            cli_output(out);
            for di in bh.diag_starts.len {
                var derr: u8[>..] = [];
                format(derr, "ignored optional metadata: ", bh.diag_bytes[bh.diag_starts[di]..bh.diag_ends[di]], "\n");
                write_stderr(derr);
            }
            exit(0);
        }
        // exports (sorted lexicographically)
        var order: i64[>..] = [];
        for i in m.exports.len { order.push(i); }
        // Insertion sort by name bytes
        for i in 1..order.len {
            let key = order[i];
            let kname = raw[m.exports[key].name.start..m.exports[key].name.end];
            var j = i - 1;
            while j >= 0 {
                let jname = raw[m.exports[order[j]].name.start..m.exports[order[j]].name.end];
                // Bytewise comparison
                var less = false;
                let min_l = if kname.len < jname.len { kname.len } else { jname.len };
                var decided = false;
                for c in 0..min_l {
                    if kname[c] != jname[c] {
                        less = kname[c] < jname[c];
                        decided = true;
                        break;
                    }
                }
                if !decided { less = kname.len < jname.len; }
                if less {
                    order[j + 1] = order[j];
                    j -= 1;
                } else {
                    break;
                }
            }
            order[j + 1] = key;
        }
        var out: u8[>..] = [];
        for idx_e in order {
            let ex = m.exports[idx_e];
            format(out, raw[ex.name.start..ex.name.end], "\t", wtype::external_kind_name(ex.kind), "(", ex.index, ")\n");
        }
        cli_output(out);
        exit(0);
    }

    // run command
    var module_pool = wdec::Module {};
    var eng = wrt::Engine { pool: module_pool, .. };
    let ei = wrt::engine_init(eng, cfg);
    if !wtype::err_is_ok(ei) { fail_wtime(ei); }
    let mod_id, ec = wrt::engine_compile_single(eng, raw);
    if !wtype::err_is_ok(ec) { fail_wtime(ec); }

    var store = wrt::Store {};
    wrt::store_init(store, eng);
    let inst_id, einst = wrt::instantiate_module(eng, store, mod_id);
    if !wtype::err_is_ok(einst) { fail_invocation(eng, store, einst); }

    let ext, found = wrt::store_instance_export(store, inst_id, export_name);
    if !found {
        fail_cli(1, "Link: unknown export");
    }
    if ext.kind != wtype::ExternalKind.Func {
        var msg: u8[>..] = [];
        format(msg, export_name, " is not a function");
        fail_cli(1, msg);
    }

    let outcome = wrt::invoke_func(eng, store, ext.addr, run_args);
    match outcome.kind {
        Returned => {
            var out: u8[>..] = [];
            for i in outcome.results_start..outcome.results_start + outcome.results_len {
                print_result(out, store, store.last_results[i], false);
                out.push('\n');
            }
            cli_output(out);
            exit(0);
        },
        Exception => {
            var msg: u8[>..] = [];
            msg.append("uncaught guest exception: ExceptionRef(");
            wtype::format_handle(msg, outcome.exception.owner, outcome.exception.idx, outcome.exception.gen);
            msg.push(')');
            fail_cli(4, msg);
        },
        Paused => { fail_cli(4, "unexpected worker pause outside the scheduler"); },
        Suspended => {
            var msg: u8[>..] = [];
            msg.append("guest suspended at Tag(");
            wtype::format_handle(msg, outcome.tag.store, outcome.tag.addr, 0);
            msg.append(") with [");
            for i in outcome.results_len {
                if i > 0 { msg.append(", "); }
                print_result(msg, store, store.last_results[outcome.results_start + i], true);
            }
            msg.push(']');
            fail_cli(4, msg);
        },
        Error => {
            fail_invocation(eng, store, outcome.err);
        },
    }
}
