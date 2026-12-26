// scripts/test.py supplies a small v2-mapped Wasm guest with two workers.
// The tests require no checkout of the companion compiler or CLI.
import std;
import os;
import types.error;
import decode.module;
import runtime.store;
import goose_host.schedule_trace;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}
fn check(e: wtype::Error) { require(wtype::err_is_ok(e), e.msg); }

fn failed(e: wtype::Error) -> bool { return !wtype::err_is_ok(e); }

fn test_epochs() {
    var p = wdebug::Schedule {};
    var x = wdebug::Machine { run: wdebug::Run { mode: wdebug::Mode.Record, input: 0 }, .. };
    let _ = wdebug::access_cell(p, x, wdebug::Op.Store, 0, 0, 71);
    // Publishing a value in a different slot with CAS orders the reader.
    let ok = wdebug::access_cell(p, x, wdebug::Op.Cas, 1, 0, 1);
    x.tid = 1;
    let ready = wdebug::access_cell(p, x, wdebug::Op.AtomicLoad, 1, 0, 0);
    let read = wdebug::access_cell(p, x, wdebug::Op.Load, 0, 0, 0);
    require(ok == 0 && ready == 1 && read == 71 && x.conflicts == 0, "release acquire");
    // T2 can still race with the original writer, despite executing last.
    x.tid = 2;
    let _ = wdebug::access_cell(p, x, wdebug::Op.Load, 0, 0, 0);
    require(x.conflicts == 1 && p.conflicts[0].earlier == 0, "unrelated reader");
    let _ = wdebug::access_cell(p, x, wdebug::Op.Load, 2, 0, 0);
    let _ = wdebug::access_cell(p, x, wdebug::Op.AtomicLoad, 2, 0, 0);
    x.tid = 3;
    let _ = wdebug::access_cell(p, x, wdebug::Op.Cas, 2, 0, 1);
    require(x.conflicts == 2 && p.conflicts[1].earlier == 5, "mixed access history");
}

fn main() {
    test_epochs();
    var raw: u8[>..] = [];
    while read_stdin(raw, 4096) { require(raw.len <= 1048576, "size"); }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var d = wdebug::Session {};
    var p = wdebug::Schedule { input: 7, .. };
    check(wdebug::prepare(eng, d, raw, true));
    require(!eng.config.features.threads, "no native threads");
    check(wdebug::run_workers(eng, d, p, "0012", wdebug::Execution.Normal));
    require(p.dispatches == 2 && d.stops.len == 0 && p.actions.len == 0 && !d.complete, "normal execution");
    check(wdebug::run_workers(eng, d, p, "", wdebug::Execution.Scan));
    require(p.dispatches == 1 && p.conflict_count > 0 && !d.complete, "no false ordering from a linear run");
    require(failed(wdebug::run_workers(eng, d, p, "2")), "worker not created yet");
    require(failed(wdebug::run_workers(eng, d, p, "0012", wdebug::Execution.Exact)), "short path");
    require(failed(wdebug::run_workers(eng, d, p, "00121100")), "extra choice");
    check(wdebug::run_workers(eng, d, p, "0012"));
    require(d.complete && d.stops.len == 7 && d.checkpoints.len == 0 && p.choices[..] == "0012110" &&
        p.conflict_count == 3 && p.reads.len == 5 && p.dispatches == 2 && p.duplicate > p.original &&
        p.actions[p.duplicate].value == 7 && p.actions[p.original].tid == 1, "two private packets and one duplicate");
    let again = wdebug::Execution.Replay;
    var file: u8[>..] = [];
    require(failed(wdebug::save_schedule(raw, d, p, file)), "must verify before saving");
    for i in [6, 3, 0, 2, 4, 1, 5] { check(wdebug::run_workers(eng, d, p, "", again, i)); }
    require(!p.verified, "a partial seek cannot verify all stores");
    check(wdebug::run_workers(eng, d, p, "", again));
    check(wdebug::save_schedule(raw, d, p, file));

    p.masks[0] ^= 1;
    require(failed(wdebug::run_workers(eng, d, p, "", again)), "ready mask");
    p.masks[0] ^= 1;
    d.stops[2].tid = 1;
    require(failed(wdebug::run_workers(eng, d, p, "", again, 2)), "worker identity");
    d.stops[2].tid = 2;
    p.reads[1].tid = 2;
    require(failed(wdebug::run_workers(eng, d, p, "", again)), "read owner");
    p.reads[1].tid = 1;
    p.actions[p.original].value++;
    require(failed(wdebug::run_workers(eng, d, p, "", again)), "dispatch value");
    p.actions[p.original].value--;
    p.terminal[32] ^= 1;
    require(failed(wdebug::run_workers(eng, d, p, "", again)), "private terminal state");
    p.terminal[32] ^= 1;
    if d.dense.len > 0 {
        d.dense[0] ^= 1;
        require(failed(wdebug::run_workers(eng, d, p, "", again)), "dense terminal image");
        d.dense[0] ^= 1;
    }
    check(wdebug::run_workers(eng, d, p, "", again));

    var copy = wdec::Module {};
    var env = wrt::Engine { pool: copy, .. };
    var opened = wdebug::Session {};
    var restored = wdebug::Schedule {};
    file[24] ^= 1;
    require(failed(wdebug::open_schedule(env, opened, restored, file)), "checksum");
    file[24] ^= 1;
    check(wdebug::open_schedule(env, opened, restored, file));
    require(restored.verified && restored.frozen && restored.choices[..] == p.choices[..] &&
        restored.terminal[..] == p.terminal[..] && opened.values[..] == d.values[..], "reopened");
    check(wdebug::compare_schedule(env, opened, restored, p));
    restored.reads.clear();
    require(failed(wdebug::run_workers(env, opened, restored, "0012")), "no live fallback");

    // Consume a single group allowance across turns, spawns and allocators.
    let fuel = eng.config.limits.fuel;
    eng.config.limits.fuel = fuel - p.remaining - 1;
    let err = wdebug::run_workers(eng, d, p, "0012");
    require(err.msg == "fuel exhausted" && !d.complete, "shared fuel");
    eng.config.limits.fuel = fuel;
    p.synthetic = true;
    check(wdebug::run_workers(eng, d, p, "0012"));
    require(p.reads[1].value == 1 && p.reads[2].value == 8 * 48271, "virtual clock and random");
    p.frozen = true;
    p.reads[1].value++;
    require(failed(wdebug::run_workers(eng, d, p, "0012")), "invalid virtual observations");
    p.frozen = false;
    eng.config.limits.max_store_memory_bytes = d.memory_bytes - 1;
    require(failed(wdebug::run_workers(eng, d, p, "0012")) && !d.complete, "aggregate memory");
    print("worker schedule and replay passed");
}
