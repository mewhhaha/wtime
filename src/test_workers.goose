// Port of wtime-conformance's worker tests, including a short watchdog.
import std;
import os;
import types.features;
import types.types;
import conformance.wast;
import conformance.report;

fn check_worker(src: const u8[:], timeout_ms: i64, failures: i64, watchdog: bool) -> i64 {
    var msg: u8[>..] = [];
    var notes: u8[>..] = [];
    let r = wconf::run_wast_script(src, wconf::suite_config("all-phase3-core"), false, msg, notes, timeout_ms);
    let expired = find(msg, "watchdog timeout") >= 0 && find(msg, "cancelled and joined") >= 0;
    if r.failed != failures || r.workers != 1 || (r.selected != 1 && !(watchdog && r.selected == 0)) || r.unsupported != 0 || expired != watchdog {
        print("worker failed selected=", r.selected, " failed=", r.failed, " workers=", r.workers,
              " unsupported=", r.unsupported, " ", src, " ", msg);
        exit(1);
    }
    return r.selected;
}

// The original 10 ms test requires cancellation and joining. The deadline
// also covers Wasm compilation. If it expires before dispatch, exercise
// cancellation of the running invocation separately.
fn check_timeout(src: const u8[:]) {
    if check_worker(src, 10, 1, true) == 0 {
        if check_worker(src, 1000, 1, true) != 1 {
            print("worker never reached the guest invocation ", src);
            exit(1);
        }
    }
}

// Rust t013_case_03 checks the host log in addition to the script result.
fn check_prints() {
    var msg: u8[>..] = [];
    var notes: u8[>..] = [];
    var prints = wconf::SpectestPrints {};
    let src = "(module (import \"spectest\" \"print_i32\" (func $p (param i32))) (func (export \"print\") i32.const 42 call $p)) (invoke \"print\")";
    let cfg = wconf::suite_config("mvp");
    let r = wconf::run_wast_script(src, cfg, false, msg, notes, 1000, prints);
    if r.passed != 1 || r.failed != 0 || prints.ends.len != 1 || prints.ends[0] != 1 ||
        prints.values[0].kind != wtype::ValKind.I32 || wtype::val_as_i32(prints.values[0]) != 42 {
        print("print_i32 log mismatch ", msg);
        exit(1);
    }
    let more = "(module (import \"spectest\" \"print\" (func $p)) (import \"spectest\" \"print_i32_f32\" (func $q (param i32 f32))) (func (export \"f\") call $p i32.const -2 f32.const 1 call $q)) (invoke \"f\")";
    let r2 = wconf::run_wast_script(more, cfg, false, msg, notes, 1000, prints);
    if r2.passed != 1 || prints.ends.len != 3 || prints.ends[1] != 1 || prints.ends[2] != 3 ||
        wtype::val_as_i32(prints.values[1]) != -2 || wtype::val_as_f32_bits(prints.values[2]) != 0x3f800000 {
        print("spectest argument order mismatch ", msg);
        exit(1);
    }
}

fn main() {
    check_prints();
    let _ = check_worker("(module) (thread $t (module (func (export \"x\") (result i32) i32.const 1)) (assert_return (invoke \"x\") (i32.const 2))) (wait $t)", 1000, 1, false);
    check_timeout("(module) (thread $t (module (func (export \"x\") (loop br 0))) (invoke \"x\")) (wait $t)");
    let _ = check_worker("(module) (thread $t (module (func (export \"x\") (result i32) i32.const 1)) (assert_return (invoke \"x\") (i32.const 1)))", 1000, 0, false);
    check_timeout("(module) (thread $t (module (memory 1 1 shared) (func (export \"x\") i32.const 0 i32.const 0 i64.const -1 memory.atomic.wait32 drop)) (invoke \"x\")) (wait $t)");
}
