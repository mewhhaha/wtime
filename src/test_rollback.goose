// Ported from Rust wtime-runtime's instantiation rollback and T043 cases.
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.host;
import runtime.exec;
import runtime.gc;
import runtime.backtrace;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("rollback: ", label); exit(1); }
}

fn compile(eng: wrt::Engine&, bytes: const u8[:]) -> wrt::ModuleHandle {
    let m, e = wrt::engine_compile_module(eng, bytes);
    if !wtype::err_is_ok(e) { print("compile ", e.msg); exit(1); }
    return m;
}

fn trap(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle) {
    let _, e = wrt::instantiate_module(eng, s, m);
    require(e.kind == wtype::ErrorKind.Trap, "expected trap");
}

fn private_allocations(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    s.limits.max_gc_mark_work = 16;
    let base = compile(eng, [0,97,115,109,1,0,0,0,4,5,1,112,0,128,32]);
    let _, ei = wrt::instantiate_module(eng, s, base);
    require(wtype::err_is_ok(ei), "4096-element table");
    let failing = compile(eng, [0,97,115,109,1,0,0,0,
        1,4,1,96,0,0, 3,2,1,0, 4,4,1,112,0,1, 5,3,1,0,1, 6,6,1,127,0,65,7,11,
        9,7,1,0,65,10,11,1,0, 10,4,1,2,0,11]);
    let start = s.inst_u32s.len;
    for _ in 20 {
        trap(eng, s, failing);
        require(s.funcs.len == 0 && s.mems.len == 0 && s.tables.len == 1 && s.globals.len == 0
            && s.instances.len == 1 && s.inst_u32s.len == start && s.elems.len == 0 && s.elem_vals.len == 0
            && s.table_slots.len == 4096 && s.total_table_elems == 4096 && s.total_mem_bytes == 0,
            "private allocations after element trap");
    }
}

fn imported_memory(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let mt = wtype::MemoryType { limits: wtype::Limits { min: 1, .. }, .. };
    let mem, e = wrt::store_create_memory(s, mt);
    require(wtype::err_is_ok(e), "host memory");
    wrt::store_define_link(s, "m", "mem", wrt::ExternVal { kind: wtype::ExternalKind.Memory, addr: mem.addr });
    let data = compile(eng, [0,97,115,109,1,0,0,0,2,10,1,1,'m',3,'m','e','m',2,0,1,
        11,17,2,0,65,0,11,3,'a','b','c',0,65,128,128,4,11,1,'z']);
    trap(eng, s, data);
    var buf: u8[>..] = [];
    let er = wrt::store_read_memory(s, mem, 0, 3, buf);
    require(wtype::err_is_ok(er) && buf == "abc" && s.instances.len == 0 && s.datas.len == 0, "earlier data writes");
    let start = compile(eng, [0,97,115,109,1,0,0,0,1,4,1,96,0,0,2,10,1,1,'m',3,'m','e','m',2,0,1,
        3,2,1,0,8,1,0,10,12,1,10,0,65,0,65,42,58,0,0,0,11]);
    for _ in 5 {
        trap(eng, s, start);
        require(wrt::mem_read_u8(s, mem.addr, 0) == 42 && s.funcs.len == 0 && s.instances.len == 0
            && s.mems.len == 1, "start writes to import");
        var frames: wtype::BacktraceFrame[>..] = [];
        wrt::capture_backtrace(eng, s, frames);
        require(frames.len == 1 && frames[0].func_index == 0, "start backtrace after rollback");
    }
}

fn imported_table(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let provider = compile(eng, [0,97,115,109,1,0,0,0,1,5,1,96,0,1,127,3,2,1,0,4,4,1,112,0,1,
        7,13,2,1,'t',1,0,5,'c','a','l','l','0',0,0,10,9,1,7,0,65,0,17,0,0,11]);
    let inst, ep = wrt::instantiate_module(eng, s, provider);
    require(wtype::err_is_ok(ep), "table provider");
    wrt::store_register_instance(s, inst, "m");
    let failing = compile(eng, [0,97,115,109,1,0,0,0,1,5,1,96,0,1,127,2,9,1,1,'m',1,'t',1,112,0,1,
        3,2,1,0,5,3,1,0,1,9,7,1,0,65,0,11,1,0,10,6,1,4,0,65,42,11,11,9,1,0,65,128,128,4,11,1,170]);
    trap(eng, s, failing);
    let f, ok = wrt::store_instance_export(s, inst, "call0");
    require(ok, "call0");
    let empty: wtype::Value[>..] = [];
    let out = wrt::invoke_func(eng, s, f.addr, empty);
    require(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(42), "escaped function");
}

// The provider/start pairs are the original binary inputs constructed by
// the failed_start_escaping_* tests in Rust v0.15.0's runtime lib.rs.
fn fixture(eng: wrt::Engine&, name: const u8[:], part: const u8[:]) -> wrt::ModuleHandle {
    var path: u8[>..] = [];
    format(path, "tests/fixtures/rollback/", name, "-", part, ".wasm");
    var bytes: u8[>..] = [];
    require(read_file(path, bytes), "fixture");
    return compile(eng, bytes);
}

fn call(eng: wrt::Engine&, s: wrt::Store&, i: i64, name: const u8[:], argv: const wtype::Value[:], expected: i32) {
    let f, ok = wrt::store_instance_export(s, i, name);
    require(ok, "provider export");
    let out = wrt::invoke_func(eng, s, f.addr, argv);
    require(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1
        && s.last_results[out.results_start] == wtype::val_i32(expected), name);
}

fn escapes(eng: wrt::Engine&, name: const u8[:]) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let provider = fixture(eng, name, "provider");
    let i, ei = wrt::instantiate_module(eng, s, provider);
    require(wtype::err_is_ok(ei), name);
    wrt::store_register_instance(s, i, "m");
    let empty: wtype::Value[>..] = [];
    if name == "extern" {
        let f, ok = wrt::store_instance_export(s, i, "store_it");
        require(ok, "store_it");
        let out = wrt::invoke_func(eng, s, f.addr, [wtype::val_i32(12345)]);
        require(out.kind == wrt::OutcomeKind.Returned, "externalize GC object");
        let stats, e = wrt::store_collect(s);
        require(wtype::err_is_ok(e) && stats.live == 1 && stats.reclaimed == 0, "externalized object");
        call(eng, s, i, "read_it", empty, 12345);
        return;
    }
    let failing = fixture(eng, name, "start");
    trap(eng, s, failing);
    require(s.instances.len == 2, name);
    let _, ec = wrt::store_collect(s);
    require(wtype::err_is_ok(ec), "collect after escaped start");
    if name == "continuation" {
        call(eng, s, i, "resume_slot", [wtype::val_i32(0)], 99);
        call(eng, s, i, "resume_slot", [wtype::val_i32(1)], 77);
    } else if name == "passive" {
        call(eng, s, i, "resume_s", empty, 99);
    } else {
        let ref, et = wrt::table_get(s, 0, 0);
        let tag, eg = wrt::store_exception_tag(s, ref);
        require(wtype::err_is_ok(et) && wtype::err_is_ok(eg) && s.exns[ref.idx].vals_len == 0
            && wrt::tag_signature(eng, s.tags[tag.addr]).len1 == 0, "retained exception and tag");
    }
}

fn callback(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let outer = fixture(eng, "callback", "provider");
    let inner = fixture(eng, "callback", "start");
    let trigger, et = wrt::store_create_module_host_func(eng, s, outer, 3, 0, 0);
    require(wtype::err_is_ok(et), "trigger");
    wrt::store_define_link(s, "h", "trigger", wrt::ExternVal { addr: trigger, .. });
    let i, ei = wrt::instantiate_module(eng, s, outer);
    require(wtype::err_is_ok(ei), "outer");
    let f, ok = wrt::store_instance_export(s, i, "run");
    require(ok, "outer export");
    let empty: wtype::Value[>..] = [];
    let out = wrt::invoke_func_with_host(eng, s, f.addr, empty) { k, id =>
        let _ = k; let _ = id;
        let arg = s.stack.pop();
        let getter, e = wrt::store_create_module_host_func(eng, s, inner, 3, 0, 1);
        require(wtype::err_is_ok(e), "get_s");
        wrt::store_define_link(s, "m", "get_s", wrt::ExternVal { addr: getter, .. });
        let _, err = wrt::instantiate_module_with_host(eng, s, inner) { k2, id2 =>
            let _ = k2;
            require(id2 == 1, "getter id");
            s.stack.push(arg);
            wtype::err_ok()
        };
        require(err.kind == wtype::ErrorKind.Trap && s.instances.len == 2, "active callback roots");
        wtype::err_ok()
    };
    require(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(85), "outer resume");
}

fn growth(eng: wrt::Engine&, path: const u8[:]) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var bytes: u8[>..] = [];
    require(read_file(path, bytes), "growth fixture");
    let failing = compile(eng, bytes);
    let mt = wtype::MemoryType { limits: wtype::Limits { min: 17, .. }, .. };
    let tt = wtype::TableType { element: wtype::ref_funcref(), limits: wtype::Limits { min: 1, .. }, .. };
    let mem, em = wrt::store_create_memory(s, mt);
    let table, et = wrt::store_create_table(s, tt);
    require(wtype::err_is_ok(em) && wtype::err_is_ok(et), "growth imports");
    wrt::store_define_link(s, "m", "mem", wrt::ExternVal { kind: mem.kind, addr: mem.addr });
    wrt::store_define_link(s, "m", "t", wrt::ExternVal { kind: table.kind, addr: table.addr });
    for i in 3 {
        trap(eng, s, failing);
        var buf: u8[>..] = [];
        let er = wrt::store_read_memory(s, mem, 65536, 8, buf);
        require(wtype::err_is_ok(er) && buf == "imported" && s.mem_map_count == 1
            && s.mem_chunks.len == 65536 && s.total_mem_bytes == ((18 + i) as u64) * 65536, "sparse pages");
        let v, ev = wrt::store_read_table(s, table, (2 + 2 * i) as u64);
        require(wtype::err_is_ok(ev) && v.ref_val.kind == wtype::RefKind.Null
            && s.total_table_elems == ((3 + 2 * i) as u64), "retained growth");
    }
    let next, en = wrt::store_create_memory(s, mt);
    require(wtype::err_is_ok(en) && next.addr == 1 && wrt::mem_read_u8(s, next.addr, 0) == 0, "fresh sparse memory");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_default());
    imported_table(eng);
    private_allocations(eng);
    imported_memory(eng);
    escapes(eng, "continuation");
    escapes(eng, "exception");
    escapes(eng, "passive");
    escapes(eng, "extern");
    callback(eng);
    let argv = args();
    growth(eng, argv[1]);
}
