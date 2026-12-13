import std;
import os;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import validate.streaming;
import runtime.store;
import runtime.exec;
import runtime.fast;

let WTIME_VERSION: const u8[:] = "0.14.0-goose";

let HELP_TEXT: const u8[:] =
    "wtime-cli [--profile mvp|stable-core|all-phase3-core|untrusted-worker] [--fuel N] [--] <COMMAND> MODULE.wasm [ARGS...]\n\nCommands:\n  check   MODULE.wasm                      Validate a binary WebAssembly module.\n  exports MODULE.wasm                      List declared exports (metadata-only; does not instantiate).\n  hints   MODULE.wasm                      Inspect branch-hinting custom metadata.\n  run     MODULE.wasm EXPORT [TYPE:VAL...] Instantiate and invoke an exported function.\n\nOptions:\n  --profile PROFILE  Feature profile: mvp, stable-core (default), all-phase3-core, or untrusted-worker.\n  --fuel N           Instruction fuel budget (overrides profile default).\n  -h, --help         Print this help message.\n  -V, --version      Print version information.\n\nExit codes:\n  0  Success\n  1  CLI usage, I/O, or host/link error\n  2  Malformed, invalid, unsupported, or disabled-feature module\n  3  Guest trap\n  4  Uncaught guest exception or suspension\n  5  Resource limit or cancellation\n";

fn fail_cli(code: i32, msg: const u8[:]) {
    var out: u8[>..] = [];
    format(out, "wtime-cli: ", msg, "\n");
    write_stderr(out);
    exit(code);
}

fn fail_wtime(e: wtype::Error) {
    var out: u8[>..] = [];
    out.append("wtime-cli: ");
    wtype::format_error(out, e);
    out.push('\n');
    write_stderr(out);
    exit(wtype::cli_exit_code(e.kind));
}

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
        let v, ok = parse_flt(data);
        if !ok { return wtype::Value {}, false; }
        return wtype::val_f32_bits(binary::bits_of_f32(v as! f32)), true;
    }
    if kind == "f64" {
        let v, ok = parse_flt(data);
        if !ok { return wtype::Value {}, false; }
        return wtype::val_f64_bits(binary::bits_of_f64(v)), true;
    }
    return wtype::Value {}, false;
}

fn main() {
    let argv = args();
    if argv.len <= 1 {
        write_stdout(HELP_TEXT);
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
            write_stdout(HELP_TEXT);
            exit(0);
        }
        if !after_sep && (a == "-V" || a == "--version") {
            var vout: u8[>..] = [];
            format(vout, "wtime-cli ", WTIME_VERSION, "\n");
            write_stdout(vout);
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
                format(msg, "invalid argument ", argv[pos_indices[pi]]);
                fail_cli(1, msg);
            }
            run_args.push(v);
        }
    }

    var raw: u8[>..] = [];
    if !read_file(path, raw) {
        var msg: u8[>..] = [];
        format(msg, path, ": failed to read file");
        fail_cli(1, msg);
    }
    if raw.len > cfg.limits.max_module_bytes {
        fail_wtime(wtype::err_new(wtype::ErrorKind.ResourceLimit, "module exceeds max_module_bytes"));
    }

    // Metadata-only commands: fast streaming validate for check/exports, full decode for hints
    if cmd == "check" || cmd == "exports" || cmd == "hints" {
        var m = wdec::Module {};
        if cmd == "hints" {
            let ed = wdec::decode_module(raw, cfg.features, cfg.limits, m);
            if !wtype::err_is_ok(ed) { fail_wtime(ed); }
            let ev = wval::validate_module(m, cfg.features, cfg.limits);
            if !wtype::err_is_ok(ev) { fail_wtime(ev); }
        } else {
            let ev = wval::validate_module_streaming(raw, cfg.features, cfg.limits, m);
            if !wtype::err_is_ok(ev) { fail_wtime(ev); }
        }

        if cmd == "check" {
            write_stdout("valid\n");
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
            write_stdout(out);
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
        write_stdout(out);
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
    if !wtype::err_is_ok(einst) { fail_wtime(einst); }

    let ext, found = wrt::store_instance_export(store, inst_id, export_name);
    if !found {
        var msg: u8[>..] = [];
        format(msg, "Link: export not found: ", export_name);
        fail_cli(1, msg);
    }
    if ext.kind != wtype::ExternalKind.Func {
        var msg: u8[>..] = [];
        format(msg, export_name, " is not a function");
        fail_cli(1, msg);
    }

    var outcome, handled = wrt::fast_try_invoke(eng, store, ext.addr, run_args);
    if !handled { outcome = wrt::invoke_func(eng, store, ext.addr, run_args); }
    match outcome.kind {
        Returned => {
            var out: u8[>..] = [];
            for i in outcome.results_start..outcome.results_start + outcome.results_len {
                wtype::format_value(out, store.last_results[i]);
                out.push('\n');
            }
            write_stdout(out);
            exit(0);
        },
        Exception => {
            var msg: u8[>..] = [];
            format(msg, "uncaught guest exception: exn[", outcome.exn_idx, "]");
            fail_cli(4, msg);
        },
        Suspended => {
            var msg: u8[>..] = [];
            format(msg, "guest suspended at tag[", outcome.suspend_tag, "]");
            fail_cli(4, msg);
        },
        Error => {
            fail_wtime(outcome.err);
        },
    }
}
