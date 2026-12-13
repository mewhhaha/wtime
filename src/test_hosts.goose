// Ported from wtime-runtime t040 (lib.rs) and t152 (linker.rs).
import std;
import os;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("host functions: ", label); exit(1); }
}

fn compile(eng: wrt::Engine&, bytes: const u8[:]) -> i64 {
    let m, e = wrt::engine_compile_module(eng, bytes);
    if !wtype::err_is_ok(e) { print("compile: ", e.kind, " ", e.msg); exit(1); }
    return m;
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, m: i64) -> i64 {
    let i, e = wrt::instantiate_module(eng, s, m);
    if !wtype::err_is_ok(e) { print("instantiate: ", e.kind, " ", e.msg); exit(1); }
    return i;
}

fn exact_imports() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    // Two nominally distinct function types with the same parameter and result lists.
    var bytes: u8[>..] = [0,97,115,109,1,0,0,0,1,12,2,0x50,0,0x60,0,0,0x4f,1,0,0x60,0,0];
    let m = compile(eng, bytes);
    let child, ec = wrt::store_create_module_host_func(eng, s, m, 1, 0, 0);
    let parent, ep = wrt::store_create_module_host_func(eng, s, m, 0, 0, 0);
    check(wtype::err_is_ok(ec) && wtype::err_is_ok(ep), "module host types");
    bytes.append([2,7,1,1,'h',1,'f',0,0]);
    let ordinary = compile(eng, bytes);
    bytes[bytes.len - 2] = 0x20;
    let exact = compile(eng, bytes);
    wrt::store_define_link(s, "h", "f", wrt::ExternVal { addr: child, .. });
    let _ = instantiate(eng, s, ordinary);
    let _, mismatch = wrt::instantiate_module(eng, s, exact);
    check(mismatch.kind == wtype::ErrorKind.Link && mismatch.msg == "function import type mismatch", "exact import rejects proper subtype");
    wrt::store_define_link(s, "h", "f", wrt::ExternVal { addr: parent, .. });
    let _ = instantiate(eng, s, exact);

    // A standalone final signature cannot stand in for the nominal parent.
    let empty: wtype::ValType[>..] = [];
    let added = wrt::store_add_host_func(eng, s, "h", "f", 0, 0, empty, empty);
    check(wtype::err_is_ok(added), "plain host");
    let _, plain = wrt::instantiate_module(eng, s, ordinary);
    check(plain.kind == wtype::ErrorKind.Link, "plain type has a different identity");
    bytes[bytes.len - 8] = 8;
    bytes[bytes.len - 2] = 4;
    bytes.push(0);
    let tag = compile(eng, bytes);
    let subtype_tag, e1 = wrt::store_create_module_tag(eng, s, m, 1);
    let exact_tag, e2 = wrt::store_create_module_tag(eng, s, m, 0);
    check(wtype::err_is_ok(e1) && wtype::err_is_ok(e2), "module tags");
    wrt::store_define_link(s, "h", "f", wrt::ExternVal { kind: wtype::ExternalKind.Tag, addr: subtype_tag.addr });
    let _, et = wrt::instantiate_module(eng, s, tag);
    check(et.kind == wtype::ErrorKind.Link && et.msg == "tag signature mismatch", "tags require exact identities");
    wrt::store_define_link(s, "h", "f", wrt::ExternVal { kind: wtype::ExternalKind.Tag, addr: exact_tag.addr });
    let _ = instantiate(eng, s, tag);
}

fn consume(s: wrt::Store&, k: u32, id: u32) -> wtype::Error {
    check(k == 1 && id == 2, "callback identity");
    let _ = s.stack.pop();
    return wtype::err_ok();
}

fn concrete_references() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var bytes: u8[>..] = [0,97,115,109,1,0,0,0,1,8,2,0x5f,0,0x60,1,0x63,0,0];
    let m = compile(eng, bytes);
    let inst = instantiate(eng, s, m);
    let param: wtype::ValType[1] = [eng.pool.val_types[0]];
    let empty: wtype::ValType[>..] = [];
    let _, err = wrt::store_create_host_func(eng, s, 1, 2, param, empty);
    check(err.kind == wtype::ErrorKind.Host && s.funcs.len == 0, "concrete signature needs type context");
    let _, wrong = wrt::store_create_typed_host_func(eng, s, inst, 0, 1, 2);
    check(wrong.kind == wtype::ErrorKind.Host, "struct is not callable");
    let f, ok = wrt::store_create_typed_host_func(eng, s, inst, 1, 1, 2);
    check(wtype::err_is_ok(ok), "typed host");
    let fields: wtype::Value[>..] = [];
    let obj, eo = wrt::gc_alloc_struct(eng, s, m, 0, fields, false, wtype::RefVal {});
    check(wtype::err_is_ok(eo), "allocate struct");
    var args: wtype::Value[1] = [wtype::val_ref(obj)];
    let ret = wrt::invoke_func_with_host(eng, s, f, args) { k, id => consume(s, k, id) };
    check(ret.kind == wrt::OutcomeKind.Returned && ret.results_len == 0, "accept concrete reference");
    args[0] = wtype::val_i32(0);
    let bad = wrt::invoke_func_with_host(eng, s, f, args) { k, id => consume(s, k, id) };
    check(bad.err.kind == wtype::ErrorKind.Host && s.stack.len == 0, "reject integer");
    args[0] = wtype::val_ref(wrt::store_func_ref(s, f));
    let other = wrt::invoke_func_with_host(eng, s, f, args) { k, id => consume(s, k, id) };
    check(other.err.kind == wtype::ErrorKind.Host, "reject another reference family");
    bytes.append([2,7,1,1,'h',1,'f',0,1]);
    let imports = compile(eng, bytes);
    let host, eh = wrt::store_create_module_host_func(eng, s, imports, 1, 1, 2);
    check(wtype::err_is_ok(eh), "module-bound host");
    wrt::store_define_link(s, "h", "f", wrt::ExternVal { addr: host, .. });
    let linked = instantiate(eng, s, imports);
    check(wrt::store_inst_func(s, linked, 0) == host, "import preserves identity");
    args[0] = wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.None)));
    let nullable = wrt::invoke_func_with_host(eng, s, host, args) { k, id => consume(s, k, id) };
    check(nullable.kind == wrt::OutcomeKind.Returned, "accept null struct");
}

// t109_host_null_references_preserve_family_boundaries
fn null_families() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let heaps: wtype::HeapKind[5] = [wtype::HeapKind.Any, wtype::HeapKind.Func, wtype::HeapKind.Extern, wtype::HeapKind.Exn, wtype::HeapKind.Cont];
    let nulls: wtype::HeapKind[5] = [wtype::HeapKind.None, wtype::HeapKind.NoFunc, wtype::HeapKind.NoExtern, wtype::HeapKind.NoExn, wtype::HeapKind.NoCont];
    let empty: wtype::ValType[>..] = [];
    for i in heaps.len {
        let params: wtype::ValType[1] = [wtype::vt_ref(wtype::RefType { heap: wtype::heap_abstract(heaps[i]), .. })];
        let f, e = wrt::store_create_host_func(eng, s, 1, 2, params, empty);
        check(wtype::err_is_ok(e), "register nullable signature");
        for j in nulls.len {
            let args: wtype::Value[1] = [wtype::val_ref(wtype::ref_null(wtype::heap_abstract(nulls[j])))];
            let out = wrt::invoke_func_with_host(eng, s, f, args) { k, id => consume(s, k, id) };
            if i == j { check(out.kind == wrt::OutcomeKind.Returned, "accept null in family"); }
            else { check(out.err.kind == wtype::ErrorKind.Host, "reject null of unrelated family"); }
        }
    }
}

fn results() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let empty: wtype::ValType[>..] = [];
    let args: wtype::Value[>..] = [];
    let f, err = wrt::store_create_host_func(eng, s, 0, 0, empty, empty);
    check(wtype::err_is_ok(err), "empty signature");
    let bad = wrt::invoke_func_with_host(eng, s, f, args) { k, id =>
        let _ = k; let _ = id;
        s.stack.push(wtype::val_i32(1));
        wtype::err_ok()
    };
    check(bad.err.kind == wtype::ErrorKind.Host && bad.err.msg == "function value count mismatch" && s.stack.len == 0, "wrong host result shape");

    let m = compile(eng, [0,97,115,109,1,0,0,0,1,6,1,0x60,0,2,0x7f,0x7e,3,2,1,0,7,5,1,1,'f',0,0,10,8,1,6,0,0x41,7,0x42,9,0x0b]);
    let inst = instantiate(eng, s, m);
    let guest, found = wrt::store_instance_export(s, inst, "f");
    check(found, "guest export");
    let pair: wtype::ValType[2] = [wtype::vt_i32(), wtype::vt_i64()];
    let host, eh = wrt::store_create_host_func(eng, s, 0, 0, empty, pair);
    check(wtype::err_is_ok(eh), "pair signature");
    let out = wrt::invoke_func_with_host(eng, s, host, args) { k, id =>
        let _ = k; let _ = id;
        let nested = wrt::invoke_func(eng, s, guest.addr, args);
        check(nested.kind == wrt::OutcomeKind.Returned, "nested call");
        for j in nested.results_len { s.stack.push(s.last_results[nested.results_start + j]); }
        wtype::err_ok()
    };
    check(out.kind == wrt::OutcomeKind.Returned && out.results_len == 2 && s.last_results[out.results_start] == wtype::val_i32(7)
        && s.last_results[out.results_start + 1] == wtype::val_i64(9), "nested host to guest result order");
    let swapped = wrt::invoke_func_with_host(eng, s, host, args) { k, id =>
        let _ = k; let _ = id;
        s.stack.push(wtype::val_i64(9));
        s.stack.push(wtype::val_i32(7));
        wtype::err_ok()
    };
    check(swapped.err.kind == wtype::ErrorKind.Host && swapped.err.msg == "function value type mismatch", "reject swapped types");
}

// t007 and t043. Give both stores a live global at slot zero.
fn resource_handles() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var a = wrt::Store {};
    var b = wrt::Store {};
    wrt::store_init(a, eng);
    wrt::store_init(b, eng);
    let gt = wtype::GlobalType { value: wtype::vt_i32(), mutable: true };
    let g, ea = wrt::store_create_global(eng, a, gt, wtype::val_i32(3));
    let g2, eb = wrt::store_create_global(eng, b, gt, wtype::val_i32(5));
    check(wtype::err_is_ok(ea) && wtype::err_is_ok(eb) && g.addr == g2.addr, "same slots in different stores");
    let _, foreign = wrt::store_get_global(b, g);
    check(foreign.kind == wtype::ErrorKind.Host, "foreign global");
    check(wrt::store_set_global(eng, b, g, wtype::val_i32(7)).kind == wtype::ErrorKind.Host, "foreign write");
    let v, read = wrt::store_get_global(b, g2);
    check(wtype::err_is_ok(read) && v == wtype::val_i32(5), "failed write leaves global unchanged");
    check(wrt::store_set_global(eng, b, g2, wtype::val_i32(9)).kind == wtype::ErrorKind.None, "valid global write");

    let mt = wtype::MemoryType { limits: wtype::Limits { min: 1, has_max: true, max: 1 }, .. };
    let mem, em = wrt::store_create_memory(a, mt);
    check(wtype::err_is_ok(em) && wrt::store_write_memory(a, mem, 65535, [42]).kind == wtype::ErrorKind.None, "last memory byte");
    var data: u8[>..] = [];
    let ok = wrt::store_read_memory(a, mem, 65535, 1, data);
    check(wtype::err_is_ok(ok) && data.len == 1 && data[0] == 42, "last byte read");
    let overflow = wrt::store_read_memory(a, mem, 0xffffffffffffffff, 2, data);
    check(!wtype::err_is_ok(overflow) && data.len == 1, "overflowing range");
    check(wrt::store_write_memory(a, g, 0, [0]).kind == wtype::ErrorKind.Host, "handle kind mismatch");
}

// t038 and t162, plus mixed object reservations before linking.
fn resource_limits() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_store_table_elements = 3;
    cfg.limits.max_store_objects = 3;
    let _ = wrt::engine_init(eng, cfg);
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var tt = wtype::TableType { limits: wtype::Limits { min: 2, has_max: true, max: 4 },
        index_type: wtype::IndexType.I64, element: wtype::ref_funcref() };
    let table, et = wrt::store_create_table(s, tt);
    check(wtype::err_is_ok(et), "table64");
    let _, over = wrt::store_create_table(s, tt);
    check(over.kind == wtype::ErrorKind.ResourceLimit && s.total_table_elems == 2, "table budget");
    tt.limits.min = 1;
    let _, partial = wrt::store_create_table(s, tt);
    check(wtype::err_is_ok(partial), "remaining table budget");
    tt.element.nullable = false;
    let _, invalid = wrt::store_create_table(s, tt);
    check(invalid.kind == wtype::ErrorKind.Host, "non-defaultable table");
    let bad = wrt::store_write_table(eng, s, table, 0, wtype::val_ref(wtype::ref_extern(3)));
    check(bad.kind == wtype::ErrorKind.Host, "table reference type");
    let guest = compile(eng, [0,97,115,109,1,0,0,0,1,4,1,0x60,0,0,3,2,1,0,10,4,1,2,0,11]);
    let _, reservation = wrt::instantiate_module(eng, s, guest);
    check(reservation.kind == wtype::ErrorKind.ResourceLimit && s.funcs.len == 0 && s.instances.len == 0, "atomic object reservation");
    let empty: wtype::ValType[>..] = [];
    let f, ef = wrt::store_create_host_func(eng, s, 0, 0, empty, empty);
    check(wtype::err_is_ok(ef), "use final object slot");
    let ref = wtype::val_ref(wrt::store_func_ref(s, f));
    check(wrt::store_write_table(eng, s, table, 1, ref).kind == wtype::ErrorKind.None, "table write");
    let loaded, el = wrt::store_read_table(s, table, 1);
    check(wtype::err_is_ok(el) && loaded == ref, "table read");
    let failed = wrt::store_add_host_func(eng, s, "h", "extra", 0, 1, empty, empty);
    check(failed.kind == wtype::ErrorKind.ResourceLimit && s.links.len == 0, "failed registration publishes no name");

    var legacy_pool = wdec::Module {};
    var legacy = wrt::Engine { pool: legacy_pool, .. };
    let _ = wrt::engine_init(legacy, wtype::Config { features: wtype::features_mvp(), .. });
    var old = wrt::Store {};
    wrt::store_init(old, legacy);
    for j in 3 {
        var mt = wtype::MemoryType {};
        if j == 0 { mt.shared = true; mt.limits = wtype::Limits { min: 0, has_max: true, max: 1 }; }
        if j == 1 { mt.index_type = wtype::IndexType.I64; }
        if j == 2 { mt.page_size_log2 = 0; }
        let _, disabled = wrt::store_create_memory(old, mt);
        check(disabled.kind == wtype::ErrorKind.DisabledFeature && old.mems.len == 0, "MVP memory feature check");
    }
    let _, foreign = wrt::store_create_module_host_func(eng, old, guest, 0, 0, 0);
    check(foreign.kind == wtype::ErrorKind.Host && old.funcs.len == 0, "foreign module host context");
}

fn interrupted_recursion() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // f(n) = n + f(n-1), f(0) = 0. Checkpoint in both descent and
    // return paths, then interrupt a call with multiple live frames.
    let bytes: u8[51] = [0,97,115,109,1,0,0,0,1,6,1,96,1,127,1,127,3,2,1,0,7,5,1,1,102,0,0,
                         10,22,1,20,0,32,0,4,127,32,0,32,0,65,1,107,16,0,106,5,65,0,11,11];
    let mid = compile(eng,bytes);
    let inst = instantiate(eng,s,mid);
    let f,found = wrt::store_instance_export(s,inst,"f");
    check(found,"recursive export");
    s.poll_interrupt = true;
    s.quantum = 7;
    for pass in 3 {
        var polls: i64 = 0;
        let out = wrt::invoke_func_with_host(eng,s,f.addr,[wtype::val_i32(32)]) { kind,id =>
            check(kind == wrt::HOST_INTERRUPT,"expected interrupt poll");
            polls += 1;
            if pass == 1 && polls == 4 { wtype::err_new(wtype::ErrorKind.Host,"stop") } else { wtype::err_ok() }
        };
        check(eng.fast_fns[eng.modules[mid].bodies_start].entry >= 0,"register execution");
        check(s.frames.len == 0 && s.stack.len == 0 && s.locals.len == 0,"interrupted stacks");
        if pass == 1 {
            check(polls == 4 && out.kind == wrt::OutcomeKind.Error && out.err.msg == "stop","interrupt");
        } else {
            check(polls > 4 && out.kind == wrt::OutcomeKind.Returned &&
                s.last_results[out.results_start] == wtype::val_i32(528),"resumed recursion");
        }
    }
}

fn main() {
    interrupted_recursion();
    exact_imports();
    concrete_references();
    null_families();
    results();
    resource_handles();
    resource_limits();
}
