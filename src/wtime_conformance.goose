import std;
import os;
import types.features;
import conformance.sexpr;
import conformance.wat;
import conformance.wast;

fn main() {
    let argv = args();
    if argv.len < 2 {
        write_stdout("usage: wtime-conformance encode INPUT.wat -o OUTPUT.wasm\n       wtime-conformance run [--profile mvp|stable-core|all-phase3-core] SCRIPT.wast [SCRIPT2.wast ...]\n");
        exit(0);
    }

    let cmd = argv[1];
    if cmd == "encode" {
        if argv.len < 5 || argv[3] != "-o" {
            write_stderr("wtime-conformance: usage: encode INPUT.wat -o OUTPUT.wasm\n");
            exit(1);
        }
        var src: u8[>..] = [];
        if !read_file(argv[2], src) {
            write_stderr("wtime-conformance: failed to read input WAT\n");
            exit(1);
        }
        var wasm: u8[>..] = [];
        let ok, err = wconf::encode_wat_text(src, wasm);
        if !ok {
            var msg: u8[>..] = [];
            format(msg, "wtime-conformance: ", err, "\n");
            write_stderr(msg);
            exit(2);
        }
        if !write_file(argv[4], wasm) {
            write_stderr("wtime-conformance: failed to write output Wasm\n");
            exit(1);
        }
        exit(0);
    }
    if cmd == "run" {
        var cfg = wtype::config_all_phase3();
        var first: i64 = 2;
        if argv.len > 3 && argv[2] == "--profile" {
            if argv[3] == "mvp" { cfg.features = wtype::features_mvp(); }
            else if argv[3] == "stable-core" { cfg = wtype::config_default(); }
            else if argv[3] != "all-phase3-core" { write_stderr("unknown profile\n"); exit(1); }
            first = 4;
        }
        if argv.len <= first {
            write_stderr("wtime-conformance: run requires at least one .wast path\n");
            exit(1);
        }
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
            let r = wconf::run_wast_script(src, cfg, rep);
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
        write_stdout(sum);
        exit(if total_failed == 0 && total_unsupported == 0 { 0 } else { 1 });
    }
    write_stderr("wtime-conformance: unknown command\n");
    exit(1);
}
