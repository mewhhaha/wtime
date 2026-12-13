// Inputs copied from the byte constants in Rust v0.15.0's continuation.rs.
import std;
import os;
import types.types;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.gc;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("continuations: ", label); exit(1); }
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, fixture: const u8[:]) -> i64 {
    wrt::store_init(s, eng);
    var path: u8[>..] = [];
    format(path, "tests/fixtures/continuations/", fixture, ".wasm");
    var bytes: u8[>..] = [];
    require(read_file(path, bytes), "fixture");
    let mid, err = wrt::engine_compile_module(eng, bytes);
    require(wtype::err_is_ok(err), "compile");
    if fixture == "gc" {
        let empty: wtype::ValType[>..] = [];
        let e = wrt::store_add_host_func(eng, s, "env", "collect", 0, 0, empty, empty);
        require(wtype::err_is_ok(e), "register");
    }
    let inst, e = wrt::instantiate_module(eng, s, mid);
    require(wtype::err_is_ok(e), "instantiate");
    return inst;
}

fn invoke(eng: wrt::Engine&, s: wrt::Store&, i: i64, name: const u8[:]) -> wrt::RunOutcome {
    let f, ok = wrt::store_instance_export(s, i, name);
    require(ok, "missing export");
    let empty: wtype::Value[>..] = [];
    return wrt::invoke_func_with_host(eng, s, f.addr, empty) { k, id =>
        require(k == 0 && id == 0, "collector identity");
        let stats, e = wrt::store_collect(s);
        require(wtype::err_is_ok(e) && stats.live >= 2, "detached local");
        wtype::err_ok()
    };
}

fn check_result(s: const wrt::Store&, out: wrt::RunOutcome, expected: i32) {
    if out.kind != wrt::OutcomeKind.Returned || out.results_len != 1 || s.last_results[out.results_start] != wtype::val_i32(expected) {
        print("expected ", expected, " got ", out.kind, " ", out.err.msg); exit(1);
    }
}

fn guest(eng: wrt::Engine&, fixture: const u8[:], expected: i32) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, fixture);
    let out = invoke(eng, s, i, "run");
    check_result(s, out, expected);
    if fixture == "generator" {
        let bound = invoke(eng, s, i, "bound");
        check_result(s, bound, 19);
        let twice = invoke(eng, s, i, "twice");
        require(twice.err.kind == wtype::ErrorKind.Trap, "second resume");
    }
    let stats, err = wrt::store_collect(s);
    require(wtype::err_is_ok(err) && stats.live == 0, "unreachable continuations");
}

fn unhandled(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    let out = invoke(eng, s, i, "run");
    require(out.kind == wrt::OutcomeKind.Suspended && out.results_len == 1 && s.last_results[out.results_start] == wtype::val_i32(7), "suspension payload");
    let token = wtype::val_ref(out.continuation);
    let stats, err = wrt::store_collect(s);
    require(wtype::err_is_ok(err) && stats.live == 1, "suspension published");
    let resume, ok = wrt::store_instance_export(s, i, "resume");
    require(ok, "resume export");
    let resumed = wrt::invoke_func(eng, s, resume.addr, [token]);
    require(resumed.kind == wrt::OutcomeKind.Returned, "resume unhandled suspension");
    check_result(s, resumed, 9);
}

fn release_cycles(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    s.limits.max_continuation_bytes = 0;
    let failed = invoke(eng, s, i, "run");
    require(failed.err.kind == wtype::ErrorKind.ResourceLimit && s.conts.len == 0, "capture byte limit");
    s.limits.max_continuation_bytes = 1048576;
    for _ in 64 {
        let out = invoke(eng, s, i, "run");
        require(out.kind == wrt::OutcomeKind.Suspended, "repeated suspension");
        let v = wtype::val_ref(out.continuation);
        var token, e = wrt::root_value(s, v);
        require(wtype::err_is_ok(e), "register suspension");
        wrt::release_published(s, [v]);
        let kept, ok = wrt::store_collect(s);
        require(wtype::err_is_ok(ok) && kept.live == 1 && wrt::continuation_ready(s, v.ref_val).kind == wtype::ErrorKind.None, "suspension token");
        wrt::store_cancel(s);
        let cancelled = invoke(eng, s, i, "run");
        require(cancelled.err.kind == wtype::ErrorKind.ResourceLimit && cancelled.err.msg == "execution cancelled", "cancel");
        wrt::store_reset_cancellation(s);
        require(wrt::release_root(s, token).kind == wtype::ErrorKind.None, "release token");
        let stats, collected = wrt::store_collect(s);
        require(wtype::err_is_ok(collected) && stats.live == 0 && s.conts.len == s.cont_free.len
            && s.cont_frames.len == 0 && s.cont_vals.len == 0 && s.cont_labels.len == 0 && s.active_roots.len == 0,
            "release after cancellation");
        require(!wrt::continuation_valid(s, v.ref_val), "stale after release");
    }
    require(s.conts.len == 1, "same slot reused");
}

fn resume_fuel(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let i = instantiate(eng, s, "unhandled");
    s.fuel_active = true;
    s.fuel_remaining = 2;
    let out = invoke(eng, s, i, "run");
    require(out.kind == wrt::OutcomeKind.Suspended, "suspend with fuel");
    s.fuel_remaining = 100;
    let resume, ok = wrt::store_instance_export(s, i, "resume");
    require(ok, "resume export");
    let ret = wrt::invoke_func(eng, s, resume.addr, [wtype::val_ref(out.continuation)]);
    require(ret.err.kind == wtype::ErrorKind.ResourceLimit && find(ret.err.msg, "fuel") >= 0, "saved fuel");
}

fn foreign_function(eng: wrt::Engine&) {
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a, eng);
    wrt::store_init(b, eng);
    let empty: wtype::ValType[>..] = [];
    let refs: wtype::ValType[1] = [wtype::vt_funcref()];
    let f, e = wrt::store_create_host_func(eng, a, 0, 0, empty, empty);
    let id, ei = wrt::store_create_host_func(eng, b, 0, 0, refs, refs);
    require(wtype::err_is_ok(e) && wtype::err_is_ok(ei) && f == id, "host identity slots");
    let error = wrt::invoke_func_with_host(eng, b, id, [wtype::val_ref(wrt::store_func_ref(a, f))]) { k, h =>
        let _ = k; let _ = h;
        wtype::err_ok()
    };
    require(error.err.kind == wtype::ErrorKind.Host, "reject foreign function");
}

fn filtered_roots(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    s.limits.max_gc_bytes = 208;
    let empty: wtype::Value[>..] = [];
    let obj, ok = wrt::gc_alloc_struct(eng, s, 0, 0, empty, false, wtype::RefVal {});
    require(wtype::err_is_ok(ok), "allocate object");
    var locals: wtype::Value[>..] = [];
    var operands: wtype::Value[>..] = [];
    locals.resize(512, wtype::val_i64(7));
    locals[250] = wtype::val_ref(obj);
    operands.resize(256, wtype::val_i32(9));
    let idx, e = wrt::reserve_continuation(s, wrt::ContRec {}, operands, locals);
    require(wtype::err_is_ok(e) && s.gc_objs[s.conts[idx].gc_slot].fields_len == 1 && s.gc_bytes == 192, "traceable roots only");
    var refs: wtype::Value[>..] = [];
    refs.resize(64, wtype::val_ref(obj));
    let _, too_many = wrt::reserve_continuation(s, wrt::ContRec {}, empty, refs);
    require(too_many.kind == wtype::ErrorKind.ResourceLimit && s.conts.len == 1, "GC budget before capture");
}

fn reservation(eng: wrt::Engine&) {
    var s = wrt::Store {};
    let inst = instantiate(eng, s, "generator");
    let f = wrt::store_inst_func(s, inst, 2);
    let empty: wtype::Value[>..] = [];
    let idx, e = wrt::reserve_continuation(s, wrt::ContRec { func_addr: f, mod_id: s.instances[inst].mod_id, type_idx: 1, .. }, empty, empty);
    require(wtype::err_is_ok(e), "fresh continuation");
    s.limits.max_call_depth = 0;
    let failed = wrt::install_segment(eng, s, idx, -1, 0, false) { k, id =>
        let _ = k; let _ = id;
        wtype::err_ok()
    };
    require(failed.kind == wtype::ErrorKind.ResourceLimit && !s.conts[idx].used, "reservation failure leaves continuation ready");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    guest(eng, "generator", 9);
    guest(eng, "nested", 39);
    guest(eng, "throw", 29);
    guest(eng, "gc", 77);
    guest(eng, "switch", 9);
    unhandled(eng);
    resume_fuel(eng);
    release_cycles(eng);
    foreign_function(eng);
    filtered_roots(eng);
    reservation(eng);
}
