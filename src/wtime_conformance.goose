import std;
import os;
import types.features;
import conformance.sexpr;
import conformance.wat;
import conformance.wast;
import conformance.report;
import conformance_options;

fn main() {
    let argv = args();
    if argv.len < 2 { wconf::report_fatal(wconf::RUN_USAGE); }
    let cmd = argv[1];
    if cmd == "encode" {
        if argv.len != 5 || argv[3] != "-o" {
            write_stderr("usage: encode input.wat -o output.wasm\n");
            exit(1);
        }
        var src: u8[>..] = [];
        if !read_file(argv[2], src) {
            wconf::file_failure(argv[2], "wtime-conformance: failed to read input WAT", true);
        }
        wconf::require_text(src);
        var wasm: u8[>..] = [];
        let ok, err = wconf::encode_wat_text(src, wasm);
        if !ok {
            var msg: u8[>..] = [];
            format(msg, err, "\n");
            write_stderr(msg);
            exit(1);
        }
        if !write_file(argv[4], wasm) {
            wconf::file_failure(argv[4], "wtime-conformance: failed to write output Wasm");
        }
        exit(0);
    }
    if cmd == "run" {
        // Preserve the positional script convenience form used by scripts/conformance.py.
        let profiled = argv.len > 3 && argv[2] == "--profile";
        let first: i64 = if profiled { 4 } else { 2 };
        if argv.len <= first || starts_with(argv[first], "--") {
            wconf::suite_cli(argv, wconf::COLLECT_OPCODES, wconf::COLLECT_COUNTS);
            return;
        }
        let cfg = if profiled { wconf::suite_config(argv[3]) } else { wtype::config_all_phase3() };
        var compatibility: i64 = 0;
        var total_passed: i64 = 0;
        var total_failed: i64 = 0;
        var total_setup: i64 = 0;
        var total_unsupported: i64 = 0;
        for i in first..argv.len {
            var src: u8[>..] = [];
            if !read_file(argv[i], src) {
                var msg: u8[>..] = [];
                format(msg, "wtime-conformance: failed to read ", argv[i], "\n");
                write_stderr(msg);
                exit(1);
            }
            var rep: u8[>..] = [];
            // The wg-1.0 corpus uses pre-bulk-memory segment syntax and
            // permits mutable global imports and exports. Keep strict MVP
            // for ordinary user scripts, as the reference runner does.
            let legacy = starts_with(argv[i], "mvp/") || find(argv[i], "/mvp/") >= 0;
            var script_cfg = cfg;
            if legacy { script_cfg.features.mutable_globals = true; }
            var notes: u8[>..] = [];
            let r = wconf::run_wast_script(src, script_cfg, legacy, rep, notes);
            compatibility += r.compatibility;
            total_setup += r.setup;
            total_unsupported += r.unsupported;
            total_passed += r.passed;
            total_failed += r.failed;
            if rep.len > 0 { write_stderr(rep); }
            var line: u8[>..] = [];
            format(line, argv[i], ": passed=", r.passed, " failed=", r.failed, " unsupported=", r.unsupported, " setup=", r.setup, "\n");
            write_stdout(line);
        }
        var sum: u8[>..] = [];
        format(sum, "total: passed=", total_passed, " failed=", total_failed, " unsupported=", total_unsupported, " setup=", total_setup, "\n");
        if compatibility > 0 { format(sum, "compatibility_assertions=", compatibility, "\n"); }
        write_stdout(sum);
        exit(if total_failed == 0 && total_unsupported == 0 { 0 } else { 1 });
    }
    wconf::report_fatal(wconf::RUN_USAGE);
}
