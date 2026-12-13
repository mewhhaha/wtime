// Port of wtime-conformance's worker tests, including a short watchdog.
import std;
import os;
import types.features;
import conformance.wast;
import conformance.report;

fn check_worker(src: const u8[:], timeout_ms: i64, failures: i64, watchdog: bool) {
    var msg: u8[>..] = [];
    var notes: u8[>..] = [];
    let r = wconf::run_wast_script(src, wconf::suite_config("all-phase3-core"), false, msg, notes, timeout_ms);
    let expired = find(msg, "watchdog timeout") >= 0 && find(msg, "cancelled and joined") >= 0;
    if r.failed != failures || r.workers != 1 || r.selected != 1 || r.unsupported != 0 || expired != watchdog {
        print("worker failed ", src, " ", msg);
        exit(1);
    }
}

fn main() {
    check_worker("(module) (thread $t (module (func (export \"x\") (result i32) i32.const 1)) (assert_return (invoke \"x\") (i32.const 2))) (wait $t)", 1000, 1, false);
    check_worker("(module) (thread $t (module (func (export \"x\") (loop br 0))) (invoke \"x\")) (wait $t)", 10, 1, true);
    check_worker("(module) (thread $t (module (func (export \"x\") (result i32) i32.const 1)) (assert_return (invoke \"x\") (i32.const 1)))", 1000, 0, false);
    check_worker("(module) (thread $t (module (memory 1 1 shared) (func (export \"x\") i32.const 0 i32.const 0 i64.const -1 memory.atomic.wait32 drop)) (invoke \"x\")) (wait $t)", 10, 1, true);
}
