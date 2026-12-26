// Feed the mapped tests/debug/worker.goose fixture from goose-tools on stdin.
import std;
import os;
import types.error;
import decode.module;
import runtime.store;
import goose_host.replay;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}

fn rejected(eng: wrt::Engine&, d: wdebug::Session&, message: const u8[:]) {
    var run = wdebug::Run { mode: wdebug::Mode.Replay, input: 0 };
    let err = wdebug::execute(eng, d, run);
    require(!wtype::err_is_ok(err) && err.msg == message, message);
}

fn ok(err: wtype::Error) -> bool { return wtype::err_is_ok(err); }

fn main() {
    var bytes: u8[>..] = [];
    while read_stdin(bytes, 4096) { require(bytes.len <= 1048576, "size"); }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var d = wdebug::Session {};
    require(ok(wdebug::prepare(eng, d, bytes)), "prepare");
    rejected(eng, d, "no recording at this stop");
    var record = wdebug::Run { mode: wdebug::Mode.Record, input: 7 };
    require(ok(wdebug::execute(eng, d, record)), "record");
    require(d.events.len == 4 && d.stops.len == 7 && d.events[0].value == 7 &&
        d.events[1].op == wdebug::Op.Clock && d.events[2].op == wdebug::Op.Random &&
        d.events[3].op == wdebug::Op.Dispatch && record.worker == 0, "observations");
    var seek = wdebug::Run { mode: wdebug::Mode.Replay, input: 0, until: 5 };
    require(ok(wdebug::execute(eng, d, seek)) && seek.paused &&
        seek.stop == 6 && seek.event == 3 && !seek.dispatched, "seek before dispatch");

    var store = wrt::Store {};
    var full = wdebug::Run { mode: wdebug::Mode.Record, input: 7, event: wdebug::MAX_EVENTS };
    for op, i in d.bindings {
        if op == wdebug::Op.Input {
            let err = wdebug::callback(store, d, full, i as u32);
            require(err.msg == "host event limit exceeded" && d.events.len == 4, "event bound");
        }
        if op == wdebug::Op.Disabled {
            let err = wdebug::callback(store, d, full, i as u32);
            require(err.msg == "unsupported Goose host call", "disabled ABI");
        }
    }
    let dispatch = d.events.pop();
    rejected(eng, d, "host replay diverged");
    d.events.push(dispatch);
    d.events.push(dispatch);
    rejected(eng, d, "incomplete replay");
    let _ = d.events.pop();
    d.events[3].value = 1;
    rejected(eng, d, "dispatch replay diverged");
    d.events[3] = dispatch;
    d.events[1].op = wdebug::Op.Input;
    rejected(eng, d, "host replay diverged");
    d.events[1].op = wdebug::Op.Clock;
    for i in 3 {
        d.events[i].value ^= 1;
        rejected(eng, d, "local replay diverged");
        d.events[i].value ^= 1;
    }
    d.stops[0].point = 1;
    rejected(eng, d, "source replay diverged");
    d.stops[0].point = 0;
    d.memory[0] ^= 1;
    rejected(eng, d, "memory replay diverged");
    d.memory[0] ^= 1;
    d.pages[0].index ^= 1;
    rejected(eng, d, "sparse page replay diverged");
    d.pages[0].index ^= 1;
    d.globals[0] ^= 1;
    rejected(eng, d, "global replay diverged");
    d.globals[0] ^= 1;
    var verify = wdebug::Run { mode: wdebug::Mode.Replay, input: 0 };
    require(ok(wdebug::execute(eng, d, verify)) && verify.worker == 0, "verify");

    // A replay must not fall through to a fresh host read on exhaustion.
    d.events.clear();
    rejected(eng, d, "host replay diverged");
    print("worker replay checks passed");
}
