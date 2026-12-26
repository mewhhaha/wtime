// The test runner supplies a tiny mapped Wasm loop ending in unreachable.
// No Goose compiler with debug-map support is required for this suite.
import std;
import os;
import types.error;
import decode.module;
import runtime.store;
import goose_host.trace;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}
fn check(e: wtype::Error) { require(wtype::err_is_ok(e), e.msg); }

fn main() {
    var raw: u8[>..] = [];
    while read_stdin(raw, 4096) { require(raw.len <= 1048576, "size"); }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var d = wdebug::Session {};
    var run = wdebug::Run { mode: wdebug::Mode.Record, input: 7 };
    check(wdebug::prepare(eng, d, raw));
    check(wdebug::execute(eng, d, run));
    require(d.complete && d.trap == wtype::TrapCode.Unreachable && run.dispatches == 2 &&
        run.worker == 707 && d.stops.len == 702 && d.checkpoints.len == 2, "recorded trap and output");
    require(d.checkpoints[0].fuel > d.checkpoints[1].fuel && d.checkpoint_bytes <= wdebug::CHECKPOINT_BUDGET, "budget");
    for pos in [0, 255, 256, 511, 512, 699, 701, 301] {
        var seek = wdebug::Run { mode: wdebug::Mode.Replay, input: 10, until: pos };
        check(wdebug::execute(eng, d, seek));
        require(seek.paused && seek.stop == pos + 1 &&
            seek.restored == (pos / wdebug::CHECKPOINT_INTERVAL) * wdebug::CHECKPOINT_INTERVAL, "nearest checkpoint");
    }
    // A corrupted checkpoint must diverge when the guest next reads memory.
    // Full verification ignores checkpoints and starts with a fresh allowance.
    let cp = d.checkpoints[1];
    if cp.chunks.start < cp.chunks.end { d.saved_chunks[cp.chunks.start] ^= 1; }
    else { d.saved_dense[cp.dense.start] ^= 1; }
    var seek = wdebug::Run { mode: wdebug::Mode.Replay, input: 0, until: 601 };
    let err = wdebug::execute(eng, d, seek);
    require(err.msg == "local replay diverged", "corrupted checkpoint");
    var full = wdebug::Run { mode: wdebug::Mode.Replay, input: 0 };
    check(wdebug::execute(eng, d, full));
    require(full.restored == 0 && full.trap == d.trap && full.worker == 707, "full verification");

    var data: u8[>..] = [];
    check(wdebug::save_trace(raw, d, data));
    var other = wdec::Module {};
    var env = wrt::Engine { pool: other, .. };
    var opened = wdebug::Session {};
    var copy = wdebug::Run { mode: wdebug::Mode.Record, input: 0 };
    data[data.len - 1] ^= 1;
    let bad = wdebug::open_trace(env, opened, data, copy);
    require(bad.msg == "recording checksum mismatch" && !opened.complete, "corrupt file");
    data[data.len - 1] ^= 1;
    check(wdebug::open_trace(env, opened, data, copy));
    require(opened.frozen && opened.checkpoints.len == 2 && opened.trap == d.trap &&
        opened.values[..] == d.values[..] && opened.memory[..] == d.memory[..] &&
        opened.dense[..] == d.dense[..] && copy.worker == 707, "reopen");
    var wrong = wdebug::Run { mode: wdebug::Mode.Replay, input: 0, until: 601 };
    require(wdebug::execute(eng, opened, wrong).msg == "wrong engine for recording", "checkpoint identity");
    var again = wdebug::Run { mode: wdebug::Mode.Replay, input: 0, until: 601 };
    check(wdebug::execute(env, opened, again));
    require(again.restored == 512, "reconstructed checkpoint");
    opened.reads.clear();
    var exhausted = wdebug::Run { mode: wdebug::Mode.Record, input: 7 };
    require(wdebug::execute(env, opened, exhausted).msg == "recorded input sequence diverged" &&
        !opened.complete, "exhausted frozen input cannot fall back to host");
    print("checkpoint and trap history passed");
}
