// Ported from Rust wtime-runtime's instantiation rollback and T043 cases.
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.rollback;
import runtime.host;
import runtime.externals;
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

fn private_allocations(eng: wrt::Engine&, compare: bool) {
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
    for i in 20 {
        let _,err = wrt::instantiate_module(eng,s,failing);
        require(err.kind == wtype::ErrorKind.Trap,"element trap");
        if i == 0 && compare { print(err.trap_code," ",err.msg); }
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
    let revision = s.link_revision;
    wrt::store_register_instance(s, inst, "m");
    require(s.link_revision == revision + 2, "fresh links must prevent rollback");
    wrt::store_register_instance(s, inst, "m");
    require(s.link_revision == revision + 4 && s.links.len == 2, "replacement links must prevent rollback");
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
        require(wtype::err_is_ok(er) && buf == "imported" && s.mem_pages.len == 1
            && s.mem_chunks.len == 65536 && s.total_mem_bytes == ((18 + i) as u64) * 65536, "sparse pages");
        let v, ev = wrt::store_read_table(s, table, (2 + 2 * i) as u64);
        require(wtype::err_is_ok(ev) && v.ref_val.kind == wtype::RefKind.Null
            && s.total_table_elems == ((3 + 2 * i) as u64), "retained growth");
    }
    let next, en = wrt::store_create_memory(s, mt);
    require(wtype::err_is_ok(en) && next.addr == 1 && wrt::mem_read_u8(s, next.addr, 0) == 0, "fresh sparse memory");
}

// A failed start must keep a function that a host published through a
// wrapper, even if the host callback itself returned an error (T043).
fn wrapped_escape(eng: wrt::Engine&, exception: bool) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let m = compile(eng,[0,97,115,109,1,0,0,0,1,4,1,96,0,0,2,7,1,1,'h',1,'f',0,0,
        3,2,1,0,8,1,1,10,6,1,4,0,16,0,11]);
    let empty: wtype::ValType[>..] = [];
    let host,eh = wrt::store_create_host_func(eng,s,0,0,empty,empty);
    require(wtype::err_is_ok(eh),"host function");
    wrt::store_define_link(s,"h","f",wrt::ExternVal { addr: host, .. });
    var wrapper = wtype::RefVal {};
    var guest = wtype::RefVal {};
    let _,err = wrt::instantiate_module_with_host(eng,s,m) { k,id =>
        let _ = k; let _ = id;
        guest = wrt::store_func_ref(s,(s.funcs.len-1) as u32);
        if exception {
            let tag,et = wrt::store_create_tag(s,[wtype::vt_funcref()],empty);
            require(wtype::err_is_ok(et),"exception tag");
            let ex,ec = wrt::store_create_exception(eng,s,tag,[wtype::val_ref(guest)]);
            require(wtype::err_is_ok(ec),"exception wrapper");
            wrapper = ex;
        } else {
            let obj,ec = wrt::gc_alloc_struct(eng,s,m.index,0,[wtype::val_ref(guest)],false,wtype::RefVal {});
            require(wtype::err_is_ok(ec),"GC wrapper");
            wrt::publish_value(s,wtype::val_ref(obj));
            wrapper = obj;
        }
        wtype::err_new(wtype::ErrorKind.Host,"start abort after escape")
    };
    require(err.kind == wtype::ErrorKind.Host && err.msg == "start abort after escape","host abort");
    let _,ec = wrt::store_collect(s);
    require(wtype::err_is_ok(ec) && s.instances.len == 1,"retain instance");
    let v = if exception { s.exn_vals[s.exns[wrapper.idx].vals_start] }
        else { s.gc_vals[s.gc_objs[wrapper.idx].fields_start] };
    let valid = wrt::validate_reference(s,v.ref_val);
    require(v == wtype::val_ref(guest) && wtype::err_is_ok(valid),"wrapped function");
    wrt::release_published(s,[wtype::val_ref(wrapper)]);
    let _,er = wrt::store_collect(s);
    let released = wrt::validate_reference(s,wrapper);
    require(wtype::err_is_ok(er) && !wtype::err_is_ok(released),"released wrapper");
}

// A second one-page memory fits only if the failed instance was retired.
fn compare_work(eng: wrt::Engine&, path: const u8[:]) {
    var bytes: u8[>..] = [];
    require(read_file(path,bytes),"roots fixture");
    let roots = compile(eng,bytes);
    bytes.clear();
    require(read_file("tests/fixtures/continuations/unhandled.wasm",bytes),"suspension fixture");
    let suspend = compile(eng,bytes);
    let start = compile(eng,[0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,5,3,1,0,1,8,1,0,10,5,1,3,0,0,11]);
    let empty: wtype::Value[>..] = [];
    let types: wtype::ValType[>..] = [];
    for work in 11 {
        for kind in 13 {
            var s = wrt::Store {};
            wrt::store_init(s,eng);
            s.limits.max_gc_mark_work = work;
            s.limits.max_store_memory_bytes = 65536 + 8192;
            if kind == 1 {
                for _ in 3 {
                    let ty = wtype::GlobalType {value: wtype::vt_i32(),mutable: false};
                    let _,eg = wrt::store_create_global(eng,s,ty,wtype::val_i32(1));
                    require(wtype::err_is_ok(eg),"scalar global");
                }
            } else if kind == 2 {
                let tag,et = wrt::store_create_tag(s,[wtype::vt_i32()],types);
                require(wtype::err_is_ok(et),"tag");
                let _,ee = wrt::store_create_exception(eng,s,tag,[wtype::val_i32(42)]);
                require(wtype::err_is_ok(ee),"exception");
            } else if kind == 3 || kind == 12 {
                if kind == 12 && work > 0 {
                    let _,er = wrt::root_value(s,wtype::val_i32(7));
                    require(wtype::err_is_ok(er),"scalar root");
                }
                let _,ee = wrt::create_extern_ref(s,17);
                require(wtype::err_is_ok(ee),"external");
            } else if kind == 11 {
                let f,ef = wrt::store_create_host_func(eng,s,0,0,[wtype::vt_i32(),wtype::vt_i32()],types);
                require(wtype::err_is_ok(ef),"direct host function");
                let out = wrt::invoke_func_with_host(eng,s,f,[wtype::val_i32(1),wtype::val_i32(2)]) { k,id =>
                    let _ = k; let _ = id;
                    let _ = s.stack.pop();
                    let _ = s.stack.pop();
                    trap(eng,s,start);
                    wtype::err_ok()
                };
                require(out.kind == wrt::OutcomeKind.Returned,"nested start");
            } else if kind >= 4 {
                let m = if kind == 9 { suspend } else { roots };
                let i,ei = wrt::instantiate_module(eng,s,m);
                require(wtype::err_is_ok(ei),"root provider");
                let name: const u8[:] = if kind == 9 { "run" } else if kind == 10 { "park" }
                    else if kind == 4 { "leaf" } else { "pair" };
                let f,ok = wrt::store_instance_export(s,i,name);
                require(ok,name);
                let out = wrt::invoke_func(eng,s,f.addr,empty);
                if kind == 9 || kind == 10 {
                    require(out.kind == wrt::OutcomeKind.Suspended,"suspended");
                } else {
                    require(out.kind == wrt::OutcomeKind.Returned && out.results_len == 1,name);
                    let v = s.last_results[out.results_start];
                    if kind == 6 || kind == 7 {
                        let _,er = wrt::gc_root(s,v.ref_val);
                        require(wtype::err_is_ok(er),"root object");
                        if kind == 6 { wrt::release_published(s,[v]); }
                    }
                    if kind == 8 && work > 0 {
                        let _,er = wrt::root_value(s,v);
                        require(wtype::err_is_ok(er),"root value");
                    }
                }
            }
            if kind != 11 { trap(eng,s,start); }
            let _,e = wrt::store_create_memory(s,wtype::MemoryType { limits: wtype::Limits { min: 1, .. }, .. });
            if wtype::err_is_ok(e) { print(kind," ",work," ok"); }
            else { print(kind," ",work," ",wtype::error_kind_name(e.kind)," ",e.msg); }
        }
    }
}

fn retained_tables(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let ty = wtype::TableType {element: wtype::ref_funcref(),limits: wtype::Limits {min: 1,..},..};
    let a,ea = wrt::table_alloc(s,ty,wtype::ref_func(10));
    let b,eb = wrt::table_alloc(s,ty,wtype::ref_func(11));
    require(wtype::err_is_ok(ea) && wtype::err_is_ok(eb),"allocate imports");
    let cp = wrt::checkpoint(s);
    for i in 64 {
        let old,ok = wrt::table_grow(s,b,1,wtype::ref_func(12));
        require(ok && old == (i+1) as u64 && s.table_slots.len == i+3,"extend in place");
    }
    let _,ep = wrt::table_alloc(s,ty,wtype::ref_func(13));
    let old,ok = wrt::table_grow(s,a,1,wtype::ref_func(14));
    require(wtype::err_is_ok(ep) && ok && old == 1,"relocate import");
    wrt::retire_tables(s,cp);
    let av,_ = wrt::table_get(s,a,0);
    let ax,_ = wrt::table_get(s,a,1);
    let bv,_ = wrt::table_get(s,b,0);
    let bx,_ = wrt::table_get(s,b,64);
    require(av.idx == 10 && ax.idx == 14 && bv.idx == 11 && bx.idx == 12
        && s.total_table_elems == 67 && s.tables.len == 2,"retain both growth paths");
}

fn alternating_tables(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let ty = wtype::TableType {element: wtype::ref_funcref(),
        limits: wtype::Limits {min: 4,has_max: true,max: 70},..};
    let a,ea = wrt::table_alloc(s,ty,wtype::ref_func(10));
    let b,eb = wrt::table_alloc(s,ty,wtype::ref_func(11));
    require(wtype::err_is_ok(ea) && wtype::err_is_ok(eb),"allocate alternating tables");
    let cp = wrt::checkpoint(s);
    let _,ep = wrt::table_alloc(s,ty,wtype::ref_func(12));
    require(wtype::err_is_ok(ep),"private table");
    for i in 33 {
        for addr in [a,b] {
            let old,ok = wrt::table_grow(s,addr,1,wtype::ref_func((i as u32)+100*addr));
            require(ok && old == (4+i) as u64,"alternating grow");
        }
    }
    require(s.table_slots.len < 4*75,"bounded alternating storage");
    wrt::retire_tables(s,cp);
    let _,bounds = wrt::table_get(s,a,37);
    require(!wtype::err_is_ok(bounds) && s.total_table_elems == 74,"hidden reserved entries");
    let slots = s.table_slots.len;
    for addr in [a,b] {
        let old,ok = wrt::table_grow(s,addr,3,wtype::ref_func(77));
        require(ok && old == 37 && s.table_slots.len == slots,"reuse after rollback");
        for i in 33 {
            let v,e = wrt::table_get(s,addr,(4+i) as u64);
            require(wtype::err_is_ok(e) && v.idx == (i as u32)+100*addr,"distinct initializers");
        }
    }
    s.limits.max_store_table_elements = 110;
    let _,too_big = wrt::table_grow(s,b,31,wtype::ref_func(99));
    let _,ok = wrt::table_grow(s,b,30,wtype::ref_func(88));
    let _,over_budget = wrt::table_grow(s,a,1,wtype::ref_func(99));
    require(!too_big && ok && !over_budget && s.total_table_elems == 110,"logical growth limits");
    for i in 37..70 {
        let v,e = wrt::table_get(s,b,i as u64);
        var expected: u32 = 88;
        if i < 40 { expected = 77; }
        require(wtype::err_is_ok(e) && v.idx == expected,"grow across reservation");
    }
}

fn relocated_roots(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let heap = wtype::heap_abstract(wtype::HeapKind.Any);
    let ty = wtype::TableType {element: wtype::RefType {heap: heap,..},limits: wtype::Limits {min: 4,..},..};
    let nil = wtype::ref_null(heap);
    let a,ea = wrt::table_alloc(s,ty,nil);
    let _,eb = wrt::table_alloc(s,ty,nil);
    let obj,eo = wrt::gc_alloc_array(s,0,0,[]);
    require(wtype::err_is_ok(ea) && wtype::err_is_ok(eb) && wtype::err_is_ok(eo),"allocate table root");
    let put = wrt::table_set(s,a,2,obj);
    let _,ok = wrt::table_grow(s,a,1,nil);
    let keep,ek = wrt::store_collect(s);
    require(wtype::err_is_ok(put) && ok && wtype::err_is_ok(ek) && keep.live == 1,"relocated root");
    let clear = wrt::table_set(s,a,2,nil);
    let drop,ed = wrt::store_collect(s);
    require(wtype::err_is_ok(clear) && wtype::err_is_ok(ed) && drop.reclaimed == 1,"abandoned slots are not roots");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_default());
    retained_tables(eng);
    alternating_tables(eng);
    relocated_roots(eng);
    imported_table(eng);
    let argv = args();
    private_allocations(eng,argv.len > 2);
    imported_memory(eng);
    escapes(eng, "continuation");
    escapes(eng, "exception");
    escapes(eng, "passive");
    escapes(eng, "extern");
    callback(eng);
    wrapped_escape(eng,false);
    wrapped_escape(eng,true);
    growth(eng, argv[1]);
    if argv.len > 2 { compare_work(eng,argv[2]); }
}
