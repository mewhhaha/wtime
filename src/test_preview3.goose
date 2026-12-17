// Exercise original component-host guest binaries through the embedding API.
import std;
import os;
import types.features;
import types.error;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.sections;
import component.resource;
import component.tasks;
import component.canonical;
import component.instance;
import component.indirect;
import component.error;
import wasi.clock;
import wasi.preview1;
import wasi.preview3;
import wasi.context;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

// Use a single specialization of the component loader for all Preview 3 guests.
fn instantiate(eng: wrt::Engine&, s: wrt::Store&, link: const wcomp::ComponentLinker&,
               ctx: wwasi::Preview2&, raw: const u8[:], inst: wcomp::ComponentInstance&) {
    let err = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out =>
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(err);
}

fn run(eng: wrt::Engine&, link: const wcomp::ComponentLinker&, ctx: wwasi::Preview2&,
       path: const u8[:], mode: i64, seed: u64, entropy: u8[:]) -> u64 {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    wwasi::wasi_deterministic_random(s, seed);
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing fixture");
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    instantiate(eng, s, link, ctx, raw, inst);
    let unit: wcomp::ComponentVal[0] = [];
    var result = wcomp::ComponentVal {};
    fn invoke(group: const u8[:], name: const u8[:], inputs: const wcomp::ComponentVal[:]) -> wcomp::ComponentError {
        return wcomp::call_interface(eng, s, inst, group, name, inputs, result) { event, params, out =>
            wwasi::preview3_call(ctx, s, inst, event, params, out)
        };
    }
    if mode == 1 {
        for arg in ["prog", "--v3", "go"] { wwasi::wasi_add_arg(s, arg); }
        wwasi::wasi_add_env(s, "MODE", "p3");
        wwasi::wasi_add_env(s, "TRACE", "1");
        wwasi::wasi_stdin_bytes(s, "hello-p3-stdin");
        success(invoke("", "echo-cli", unit));
        check(result.ty == wcomp::U32 && result.bits == 321, "expected 3 args, 2 env, no cwd");
        check(inst.live_handles == 0 && inst.buffered_items == 0 && inst.channel_bytes.len == 0, "CLI stream leak");
        let exit_err = invoke(wwasi::P3_RUN, "run", unit);
        check(exit_err.kind != wcomp::ComponentErrorKind.None && ctx.exited && ctx.code == 42, "exit status");
        ctx.exited = false;
    } else if mode == 2 {
        success(invoke("", "check-random", unit));
        check(result.ty == wcomp::U64, "random guest result");
        return result.bits;
    } else if mode == 3 {
        let secure = "wasi:random/random@0.3.0";
        let weak = "wasi:random/insecure@0.3.0";
        var n: wcomp::ComponentVal[1] = [wcomp::ComponentVal { ty: wcomp::U64, bits: 32, .. }];
        success(invoke(secure, "get-random-bytes", n));
        check(result.length == 32, "entropy length");
        for i in 32 { entropy[i] = inst.bytes[(result.bits as i64)+i]; }
        success(invoke(weak, "get-insecure-random-u64", unit));
        let word = result.bits;
        n[0].bits = 16777216+4096;
        success(invoke(secure, "get-random-bytes", n));
        check(result.length == 16777216, "secure size cap");
        inst.bytes.clear();
        n[0].bits = 0xffffffffffffffff;
        success(invoke(weak, "get-insecure-random-bytes", n));
        check(result.length == 16777216, "insecure size cap");
        return word;
    } else if mode == 5 {
        success(invoke(wwasi::P3_SYSTEM, "now", unit));
        let seconds = inst.children[result.first];
        let nanos = inst.children[result.first+1];
        check(seconds.ty == wcomp::S64 && seconds.bits > 1500000000 && nanos.ty == wcomp::U32 && nanos.bits < 1000000000, "system clock");
        for group in [wwasi::P3_SYSTEM, wwasi::P3_MONOTONIC] {
            success(invoke(group, "get-resolution", unit));
            check(result.ty == wcomp::U64 && result.bits > 0, "clock resolution");
        }
        let groups = ["wasi:cli/terminal-stdin@0.3.0", "wasi:cli/terminal-stdout@0.3.0", "wasi:cli/terminal-stderr@0.3.0"];
        let methods = ["get-terminal-stdin", "get-terminal-stdout", "get-terminal-stderr"];
        for i in 3 {
            success(invoke(groups[i], methods[i], unit));
            check(result.ty >= 128 && bindings.types[result.ty-128].tag == 0x6b && result.bits == 0, "unexpected terminal");
        }
    } else {
        for name in ["missing-void", "double-ret"] {
            let e = invoke("", name, unit);
            let missing = name == "missing-void";
            let kind = if missing { wcomp::ComponentErrorKind.CanonicalAbi } else { wcomp::ComponentErrorKind.Runtime };
            check(e.kind == kind && inst.tasks.len == 0, "task return protocol");
            if !missing {
                check(e.runtime_error.kind == wtype::ErrorKind.Trap && e.runtime_error.trap_code == wtype::TrapCode.Other,
                    "duplicate task return did not trap in guest");
            }
            if missing { check(e.message == "async lifted function exited without calling task.return or task.cancel", "missing task.return"); }
            else { check(e.message == "canon task.return called more than once for the active async task", "duplicate task.return"); }
        }
    }
    check(inst.tasks.len == 0, "unbalanced tasks");
    return 0;
}

// Stores own their storage, so keep each alive across all scheduler polls.
fn timers(eng: wrt::Engine&, link: const wcomp::ComponentLinker&, ctx: wwasi::Preview2&, path: const u8[:]) {
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing timer fixture");
    fn setup(s: wrt::Store&, inst: wcomp::ComponentInstance&) {
        wrt::store_init(s, eng);
        instantiate(eng, s, link, ctx, raw, inst);
    }
    let duration: wcomp::ComponentVal[1] = [wcomp::ComponentVal { ty: wcomp::U64, bits: 40000000, .. }];
    fn poll(s: wrt::Store&, inst: wcomp::ComponentInstance&, name: const u8[:], value: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
        let deadline, err = wcomp::poll_interface(eng, s, inst, "", name, duration, value) { event, params, out =>
            wwasi::preview3_call(ctx, s, inst, event, params, out)
        };
        return deadline, err;
    }
    var s0 = wrt::Store {};
    var l0 = wcomp::ComponentLinker {};
    var t0 = wcomp::ResourceTable {};
    var i0 = wcomp::ComponentInstance { bindings: l0, resources: t0, .. };
    setup(s0, i0);
    var s1 = wrt::Store {};
    var l1 = wcomp::ComponentLinker {};
    var t1 = wcomp::ResourceTable {};
    var i1 = wcomp::ComponentInstance { bindings: l1, resources: t1, .. };
    setup(s1, i1);
    var s2 = wrt::Store {};
    var l2 = wcomp::ComponentLinker {};
    var t2 = wcomp::ResourceTable {};
    var i2 = wcomp::ComponentInstance { bindings: l2, resources: t2, .. };
    setup(s2, i2);
    var s3 = wrt::Store {};
    var l3 = wcomp::ComponentLinker {};
    var t3 = wcomp::ResourceTable {};
    var i3 = wcomp::ComponentInstance { bindings: l3, resources: t3, .. };
    setup(s3, i3);
    var s4 = wrt::Store {};
    var l4 = wcomp::ComponentLinker {};
    var t4 = wcomp::ResourceTable {};
    var i4 = wcomp::ComponentInstance { bindings: l4, resources: t4, .. };
    setup(s4, i4);
    var s5 = wrt::Store {};
    var l5 = wcomp::ComponentLinker {};
    var t5 = wcomp::ResourceTable {};
    var i5 = wcomp::ComponentInstance { bindings: l5, resources: t5, .. };
    setup(s5, i5);
    var results: wcomp::ComponentVal[6] = [wcomp::ComponentVal {}; 6];
    var errors: wcomp::ComponentError[6] = [wcomp::ComponentError {}; 6];
    fn step(i: i64, value: wcomp::ComponentVal&) -> i64, wcomp::ComponentError {
        if i == 0 { return poll(s0, i0, "run-wait-for", value); }
        if i == 1 { return poll(s1, i1, "run-wait-for", value); }
        if i == 2 { return poll(s2, i2, "run-wait-for", value); }
        if i == 3 { return poll(s3, i3, "run-wait-for", value); }
        if i == 4 { return poll(s4, i4, "run-wait-for", value); }
        return poll(s5, i5, "run-wait-until", value);
    }
    let before = clock_ns();
    wcomp::run_concurrent(6, results, errors) { i, val => step(i, val) };
    let elapsed = clock_ns()-before;
    for i in 6 {
        success(errors[i]);
        check(results[i].ty == wcomp::U64 && results[i].bits >= 30000000, "timer fired too early");
    }
    check(elapsed < 210000000, "six timers did not overlap");
}

// The start section calls stdin before instantiate_prepared returns.
// A prepared plan must defer that call until the Store is attached.
fn stdin_start(eng: wrt::Engine&, link: const wcomp::ComponentLinker&, ctx: wwasi::Preview2&, path: const u8[:]) {
    var raw: u8[>..] = [];
    check(read_file(path, raw), "missing start fixture");
    var component = wcomp::Component {};
    var snapshot = wcomp::ComponentLinker {};
    var plan = wcomp::ComponentPre { component: component, host: snapshot, .. };
    success(wcomp::compile_component(eng, raw, plan));
    success(wcomp::prelink_component(eng, link, plan));
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    wwasi::wasi_stdin_bytes(s, "start-stdin");
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    var calls: i64 = 0;
    let err = wcomp::instantiate_prepared(eng, s, plan, inst) { event, params, out =>
        if event.id == wwasi::P3_INPUT { calls += 1; }
        wwasi::preview3_call(ctx, s, inst, event, params, out)
    };
    success(err);
    check(calls == 1 && inst.live_handles == 4, "stdin start call did not create its stream and future");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    success(wwasi::add_preview3(linker, ctx));
    let argv = args();
    var first: u8[32] = [0; 32];
    var second: u8[32] = [0; 32];
    let _ = run(eng, linker, ctx, argv[1], 1, 0, first);
    let _ = run(eng, linker, ctx, argv[4], 4, 0, first);
    let _ = run(eng, linker, ctx, argv[5], 5, 0, first);
    timers(eng, linker, ctx, argv[6]);
    stdin_start(eng, linker, ctx, argv[7]);
    let a = run(eng, linker, ctx, argv[2], 2, 0x1111222233334444, first);
    let b = run(eng, linker, ctx, argv[2], 2, 0x9999aaaabbbbcccc, second);
    check(a != b, "random guest isolation");
    let u = run(eng, linker, ctx, argv[3], 3, 0xdeadbeefcafebabe, first);
    let v = run(eng, linker, ctx, argv[3], 3, 0xdeadbeefcafebabe, second);
    check(first[..] != second[..] && u == v, "secure randomness and deterministic insecure stream");
}
