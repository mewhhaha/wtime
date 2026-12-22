// Ported from wtime-runtime t040 (lib.rs) and t152 (linker.rs).
import std;
import os;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host;
import runtime.host_gc;
import runtime.gc;
import runtime.packed;
import runtime.externals;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("host functions: ", label); exit(1); }
}

fn compile(eng: wrt::Engine&, bytes: const u8[:]) -> wrt::ModuleHandle {
    let m, e = wrt::engine_compile_module(eng, bytes);
    if !wtype::err_is_ok(e) { print("compile: ", e.kind, " ", e.msg); exit(1); }
    return m;
}

fn instantiate(eng: wrt::Engine&, s: wrt::Store&, m: wrt::ModuleHandle) -> i64 {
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
    let obj, eo = wrt::gc_alloc_struct(eng, s, m.index, 0, fields, false, wtype::RefVal {});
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
        check(eng.fast_fns[eng.modules[mid.index].bodies_start].entry >= 0,"register execution");
        check(s.frames.len == 0 && s.stack.len == 0 && s.locals.len == 0,"interrupted stacks");
        if pass == 1 {
            check(polls == 4 && out.kind == wrt::OutcomeKind.Error && out.err.msg == "stop","interrupt");
        } else {
            check(polls > 4 && out.kind == wrt::OutcomeKind.Returned &&
                s.last_results[out.results_start] == wtype::val_i32(528),"resumed recursion");
        }
    }
}

// Rust Store suite, wide_dynamic_callbacks_keep_simd_words_and_recover_after_a_trap.
fn vector_callback(s: wrt::Store&) -> wtype::Error {
    let base = s.stack.len-9;
    if s.stack[base] == wtype::val_v128(0,0) {
        return wtype::err_new(wtype::ErrorKind.Host,"test host trap");
    }
    for i in 5 { s.stack[base+i] = s.stack[base+i+4]; }
    s.stack.resize(base+5,wtype::Value {});
    return wtype::err_ok();
}

fn wide_callback() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let params: wtype::ValType[9] = [wtype::vt_v128();9];
    let f,e = wrt::store_create_host_func(eng,s,0,0,params,params[..5]);
    check(wtype::err_is_ok(e),"wide signature");
    var args: wtype::Value[9] = [wtype::val_v128(0,0);9];
    for i in 9 { args[i] = wtype::val_v128(i as u64,((i+1) as u64)<<8); }
    for i in 3 {
        let bad = wrt::invoke_func_with_host(eng,s,f,[wtype::val_v128(0,0);9]) { k,id =>
            let _ = k; let _ = id; vector_callback(s)
        };
        check(bad.kind == wrt::OutcomeKind.Error && bad.err.msg == "test host trap" && s.stack.len == 0,"vector trap");
        let ok = wrt::invoke_func_with_host(eng,s,f,args) { k,id =>
            let _ = k; let _ = id; vector_callback(s)
        };
        check(ok.kind == wrt::OutcomeKind.Returned && ok.results_len == 5,"vector result count");
        for j in 5 { check(s.last_results[ok.results_start+j] == args[j+4],"vector result bits"); }
    }
}

fn succeeded(e: wtype::Error) -> bool { return wtype::err_is_ok(e); }

// Port the Rust Store suite's nested roots and packed i8/i16 cases.
// A validated type section supplies one immutable struct field and
// two mutable packed arrays. No guest code or instance is needed.
fn scoped_objects() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    let m = compile(eng,[0,97,115,109,1,0,0,0,1,11,3,0x5f,1,0x7f,0,0x5e,0x77,1,0x5e,0x78,1]);
    let record,e0 = wrt::gc_layout(eng,m,0);
    let units,e1 = wrt::gc_layout(eng,m,1);
    let bytes,e2 = wrt::gc_layout(eng,m,2);
    check(wtype::err_is_ok(e0) && wtype::err_is_ok(e1) && wtype::err_is_ok(e2),"host layouts");
    var s = wrt::Store {};
    var other = wrt::Store {};
    wrt::store_init(s,eng);
    wrt::store_init(other,eng);
    var scope = wrt::RootScope {};
    let shared,es = wrt::scope_object(eng,other,scope,record,[wtype::val_i32(19)]);
    let value,ev = wrt::host_field(eng,other,shared,0);
    check(wtype::err_is_ok(es) && wtype::err_is_ok(ev) && value.lo == 19,"layout shared across stores");
    check(!succeeded(wrt::close_roots(s,scope)) && succeeded(wrt::close_roots(other,scope)),"scope identity");
    var other_pool = wdec::Module {};
    var another = wrt::Engine { pool: other_pool, .. };
    let _ = wrt::engine_init(another,wtype::config_all_phase3());
    let _ = compile(another,[0,97,115,109,1,0,0,0,1,5,1,0x5f,1,0x7f,0]);
    var foreign = wrt::Store {};
    wrt::store_init(foreign,another);
    let _,ef = wrt::scope_object(another,foreign,scope,record,[wtype::val_i32(19)]);
    check(ef.kind == wtype::ErrorKind.Host,"layout engine identity");

    let preserved,ep = wrt::scope_object(eng,s,scope,record,[wtype::val_i32(23)]);
    check(wtype::err_is_ok(ep),"outer scope");
    check(!succeeded(wrt::host_set_field(eng,s,preserved,0,wtype::val_i32(99))),"immutable field");
    for pass in 3 {
        var inner = wrt::RootScope {};
        let retired,er = wrt::scope_object(eng,s,inner,record,[wtype::val_i32(42)]);
        check(wtype::err_is_ok(er),"inner root");
        for j in 160 {
            let _,e = wrt::scope_object(eng,s,inner,record,[wtype::val_i32(j as i32)]);
            check(wtype::err_is_ok(e),"inner allocation");
        }
        let v,read = wrt::host_field(eng,s,retired,0);
        check(wtype::err_is_ok(read) && v.lo == 42,"retained inner root");
        check(succeeded(wrt::close_roots(s,inner)),"release inner scope");
        let _,expired = wrt::host_field(eng,s,retired,0);
        check(expired.kind == wtype::ErrorKind.Host,"expired before collection");
        let stats,ec = wrt::store_collect(s);
        let outer,eo = wrt::host_field(eng,s,preserved,0);
        check(wtype::err_is_ok(ec) && stats.reclaimed == 161 && wtype::err_is_ok(eo) && outer.lo == 23,"outer survives collection");
    }
    let input: u16[3] = [0,0xde00,0xffff];
    let array,ea = wrt::scope_i16_array(eng,s,scope,units,input);
    let empty,ee = wrt::scope_i16_array(eng,s,scope,units,[]);
    let abc,eb = wrt::scope_i8_array(eng,s,scope,bytes,"abc");
    check(wtype::err_is_ok(ea) && wtype::err_is_ok(ee) && wtype::err_is_ok(eb),"packed arrays");
    let matches,em = wrt::with_i16_slice(eng,s,array) { data => data.len == 3 && data[0] == 0 && data[1] == 0xde00 && data[2] == 0xffff };
    let zero,ez = wrt::with_i16_slice(eng,s,empty) { data => data.len == 0 };
    check(matches && zero && wtype::err_is_ok(em) && wtype::err_is_ok(ez),"i16 units including surrogate");
    let _,wrong = wrt::with_i16_slice(eng,s,abc) { data => data.len == 3 };
    let _,cross = wrt::with_i16_slice(eng,other,array) { data => data.len == 3 };
    check(wrong.kind == wtype::ErrorKind.Host && cross.kind == wtype::ErrorKind.Host,"packed storage and owner");
    let _,collected = wrt::store_collect(s);
    check(wtype::err_is_ok(collected) && succeeded(wrt::host_set_field(eng,s,array,1,wtype::val_i32(255))),"packed set");
    var copied: u16[3] = [0;3];
    let copy_error = wrt::copy_to_i16_slice(eng,s,array,copied);
    check(wtype::err_is_ok(copy_error) && copied[0] == 0 && copied[1] == 255 && copied[2] == 0xffff,"packed copy");
    check(succeeded(wrt::close_roots(s,scope)),"release array roots");
    let lengths: i64[5] = [0,1,7,8,9];
    let fill: u8[16] = [0xa5;16];
    for n in lengths {
        let _,eg = wrt::scope_i8_array(eng,s,scope,bytes,[0xff;16]);
        check(wtype::err_is_ok(eg) && succeeded(wrt::close_roots(s,scope)),"retire dirty bytes");
        let _,ec = wrt::store_collect(s);
        let padded,epadded = wrt::scope_i8_array(eng,s,scope,bytes,fill[..n],true);
        check(wtype::err_is_ok(ec) && wtype::err_is_ok(epadded),"padded allocation");
        var dst: u8[16] = [0xff;16];
        let size = (n+7)& -8;
        check(succeeded(wrt::copy_to_i8_slice(eng,s,padded,dst[..size])),"padded copy");
        for j in size { check(dst[j] == (if j < n { 0xa5 } else { 0 }),"zero padding"); }
        check(succeeded(wrt::close_roots(s,scope)),"release padded bytes");
    }
}

fn report(e: wtype::Error) {
    if wtype::err_is_ok(e) { print("ok"); }
    else if e.kind == wtype::ErrorKind.Trap { print(e.trap_code," ",e.msg); }
    else { print(wtype::error_kind_name(e.kind)," ",e.msg); }
}

// Compare private and shared memory at the same offsets, including a
// zero-length access at the end and overflow of the 64-bit address.
fn memory_boundaries() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_default();
    cfg.features.simd128 = false;
    cfg.features.relaxed_simd = true;
    report(wrt::engine_init(eng,cfg));
    check(succeeded(wrt::engine_init(eng,wtype::config_default())), "default engine");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let max: u64 = 0xffffffffffffffff;
    let offsets: u64[6] = [65535,65536,65535,65537,max,max];
    let lengths: i64[6] = [1,0,2,0,0,2];
    let bytes: u8[2] = [42,43];
    for shared in [false,true] {
        let m,e = wrt::store_create_memory(s,wtype::MemoryType { shared: shared,
            limits: wtype::Limits { min: 1,has_max: true,max: 1 }, .. });
        check(succeeded(e),"memory for range checks");
        var data: u8[>..] = [];
        for i in offsets.len {
            data.clear();
            report(wrt::store_write_memory(s,m,offsets[i],bytes[..lengths[i]]));
            report(wrt::store_read_memory(s,m,offsets[i],lengths[i] as u64,data));
        }
        data.clear();
        check(succeeded(wrt::store_read_memory(s,m,65535,1,data)) && data.len == 1 && data[0] == 42,
            "failed write preserves last byte");
    }
    let sizes: u64[4] = [(max >> 16),(max >> 16)+1,max,max];
    for n,i in sizes {
        let _,e = wrt::store_create_memory(s,wtype::MemoryType { shared: true,index_type: wtype::IndexType.I64,
            limits: wtype::Limits { min: 0,has_max: true,max: n },page_size_log2: if i == 3 { 0 } else { 16 } });
        report(e);
    }
}

// T036. Exercise the reusable external arena through collection. Rust's
// private global removal has no public counterpart in either runtime.
fn retired_slots() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_default();
    cfg.limits.max_store_objects = 2;
    check(succeeded(wrt::engine_init(eng,cfg)), "limited engine");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let first,e1 = wrt::create_extern_ref(s,7);
    let second,e2 = wrt::create_extern_ref(s,8);
    check(succeeded(e1) && succeeded(e2),"fill two slots");
    let ty = wtype::GlobalType { value: wtype::vt_i32(),mutable: false };
    let _,over = wrt::store_create_global(eng,s,ty,wtype::val_i32(1));
    report(over);
    wrt::release_published(s,[first]);
    let _,collected = wrt::store_collect(s);
    check(succeeded(collected),"sweep first slot");
    let _,_,stale = wrt::extern_identity(s,first);
    report(stale);
    let id,found,ok = wrt::extern_identity(s,second);
    check(succeeded(ok) && found && id == 8,"unrelated slot retained");
    let next,en = wrt::create_extern_ref(s,9);
    check(succeeded(en) && first.ref_val.idx == next.ref_val.idx && first.ref_val.gen != next.ref_val.gen,"reuse slot");
    let _,_,again = wrt::extern_identity(s,first);
    report(again);
    let n,present,live = wrt::extern_identity(s,next);
    check(succeeded(live) && present && n == 9,"new generation");
    wrt::release_published(s,[next]);
    s.externs[next.ref_val.idx].generation = 0xffffffffffffffff;
    let _,swept = wrt::store_collect(s);
    check(succeeded(swept) && s.extern_free.len == 0,"exhausted generation retired");
    let _,eg = wrt::store_create_global(eng,s,ty,wtype::val_i32(2));
    report(eg);
    // Neither external slot can be reused. Force a fresh allocation.
    s.limits.max_store_objects = 3;
    let replacement,er = wrt::create_extern_ref(s,10);
    check(succeeded(er) && replacement.ref_val.idx == 2,"no reuse after exhaustion");
}

// The memory32 limit still applies when both byte budgets are relaxed.
fn memory32_limit() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_default();
    cfg.limits.max_memory_pages = 1 << 20;
    cfg.limits.max_memory_bytes = 0xffffffffffffffff;
    cfg.limits.max_store_memory_bytes = 0xffffffffffffffff;
    check(succeeded(wrt::engine_init(eng,cfg)), "memory32 engine");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let m = compile(eng,[0,97,115,109,1,0,0,0,1,5,1,0x60,0,1,0x7f,3,2,1,0,5,3,1,0,1,
        7,5,1,1,'f',0,0,10,10,1,8,0,0x41,0x80,0x80,0x04,0x40,0,0x0b]);
    let inst = instantiate(eng,s,m);
    let f,found = wrt::store_instance_export(s,inst,"f");
    check(found,"memory32 export");
    let none: wtype::Value[0] = [];
    let ret = wrt::invoke_func(eng,s,f.addr,none);
    check(ret.kind == wrt::OutcomeKind.Returned && ret.results_len == 1
        && s.last_results[ret.results_start] == wtype::val_i32(-1)
        && s.mems[0].cur_pages == 1 && s.total_mem_bytes == 65536,"memory32 address space");
}

fn number(r: binary::Reader&) -> u64 {
    let value,ok = binary::read_u64le(r);
    check(ok,"memory fixture header");
    return value;
}

fn memory_limits(path: const u8[:]) {
    var data: u8[>..] = [];
    check(read_file(path,data),"memory fixture");
    var r = binary::reader(data);
    while r.pos < data.len {
        var pool = wdec::Module {};
        var eng = wrt::Engine { pool: pool, .. };
        var cfg = wtype::config_default();
        cfg.limits.max_memory_pages = number(r);
        cfg.limits.max_memory_bytes = number(r);
        cfg.limits.max_store_memory_bytes = number(r);
        let first = number(r) as i64;
        let size = number(r) as i64;
        let bytes,ok = binary::read_bytes(r,size);
        check(ok,"memory module");
        check(succeeded(wrt::engine_init(eng,cfg)), "memory limits");
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let m = compile(eng,bytes);
        let inst,e = wrt::instantiate_module(eng,s,m);
        if !succeeded(e) { report(e); continue; }
        let f,found = wrt::store_instance_export(s,inst,"grow");
        check(found,"grow export");
        var results: i64[>..] = [];
        for delta in [first,1,0] {
            let ret = wrt::invoke_func(eng,s,f.addr,[wtype::val_i64(delta)]);
            check(ret.kind == wrt::OutcomeKind.Returned && ret.results_len == 1,"grow outcome");
            results.push(wtype::val_as_i64(s.last_results[ret.results_start]));
        }
        print("grow ",results[0]," ",results[1]," ",results[2]);
    }
}

// The table contains (i32)->i32, ()->() and null. The numeric callee
// saves its private global, increments an imported counter, replaces the
// private global with the argument, then divides the saved value by it.
fn mixed_register_calls() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let bytes: u8[129] = [0,97,115,109,1,0,0,0,1,15,3,96,1,127,1,127,96,0,0,96,2,127,127,1,127,2,
        8,1,1,104,1,103,3,127,1,3,5,4,0,1,2,0,4,4,1,112,0,3,6,6,1,127,
        1,65,5,11,7,19,2,6,105,110,118,111,107,101,0,2,6,100,105,114,101,99,116,0,3,9,
        8,1,0,65,0,11,2,0,1,10,40,4,18,0,35,1,35,0,65,1,106,36,0,32,0,36,
        1,32,0,110,11,2,0,11,9,0,32,0,32,1,17,0,0,11,6,0,32,0,16,0,11];
    let m = compile(eng,bytes);
    let g,e = wrt::store_create_global(eng,s,wtype::GlobalType {value: wtype::vt_i32(),mutable: true},wtype::val_i32(0));
    check(wtype::err_is_ok(e),"shared counter");
    wrt::store_define_link(s,"h","g",wrt::ExternVal {kind: wtype::ExternalKind.Global,addr: g.addr});
    let first = instantiate(eng,s,m);
    let second = instantiate(eng,s,m);
    let f,_ = wrt::store_instance_export(s,first,"invoke");
    let direct,_ = wrt::store_instance_export(s,second,"direct");
    let one = wtype::val_i32(1);
    let zero = wtype::val_i32(0);
    for index in 1..4 {
        let rejected = wrt::invoke_func(eng,s,f.addr,[one,wtype::val_i32(index as i32)]);
        check(rejected.err.kind == wtype::ErrorKind.Trap,"indirect call rejected before entry");
    }
    let out = wrt::invoke_func(eng,s,f.addr,[one,zero]);
    check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(5),"indirect result");
    check(eng.fast_fns[0].entry >= 0 && s.last_results.len == 1,"mixed register execution");
    let trapped = wrt::invoke_func(eng,s,f.addr,[zero,zero]);
    check(trapped.err.kind == wtype::ErrorKind.Trap && s.trap_funcs.len == 2 &&
          s.trap_funcs[0].local_idx == 0 && s.trap_funcs[1].local_idx == 2,"mixed trap trace");
    check(s.globals[g.addr].val == wtype::val_i32(2),"no replay on trap");
    let recovered = wrt::invoke_func(eng,s,f.addr,[one,zero]);
    check(recovered.kind == wrt::OutcomeKind.Returned && s.last_results[recovered.results_start] == zero,"trap writes persist");
    s.quantum = 2;
    s.poll_interrupt = true;
    let other = wrt::invoke_func_with_host(eng,s,direct.addr,[one]) { kind,id => wtype::err_ok() };
    check(other.kind == wrt::OutcomeKind.Returned && s.last_results[other.results_start] == wtype::val_i32(5)
          && s.globals[g.addr].val == wtype::val_i32(4),"per-instance globals under polling");
    s.quantum = 0;
    s.limits.max_call_depth = 1;
    let deep = wrt::invoke_func(eng,s,f.addr,[one,zero]);
    check(deep.err.kind == wtype::ErrorKind.ResourceLimit && s.globals[g.addr].val == wtype::val_i32(4),"mixed depth limit");
}

// select branches with a payload to two result blocks or the function.
// repeat targets a loop, mixed uses forward exits, empty has only a default.
// fallback forces the stack interpreter with a ref.null instruction.
fn branch_tables() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let bytes: u8[302] = [0,97,115,109,1,0,0,0,1,6,1,96,1,127,1,127,3,8,7,0,0,0,0,0,0,0,5,3,1,0,
        1,7,63,7,6,115,101,108,101,99,116,0,0,6,114,101,112,101,97,116,0,1,5,109,105,120,101,100,0,2,
        5,101,109,112,116,121,0,3,8,102,97,108,108,98,97,99,107,0,4,6,108,111,97,100,101,100,0,5,5,103,
        117,97,114,100,0,6,10,194,1,7,25,0,2,127,2,127,65,5,32,0,14,3,0,1,0,2,0,11,65,2,
        106,11,65,3,106,11,30,1,1,127,2,64,3,64,32,1,65,1,106,33,1,32,0,65,1,107,34,0,14,1,
        1,0,11,11,32,1,11,30,0,2,64,2,64,2,64,32,0,14,2,0,1,2,11,65,2,33,0,12,1,11,
        32,0,13,0,11,32,0,11,22,0,2,127,65,6,32,0,13,0,65,7,106,32,0,14,0,1,11,65,2,106,
        11,36,0,2,64,2,64,2,64,32,0,14,2,0,1,2,11,65,2,33,0,12,1,11,32,0,65,2,110,33,
        0,11,208,112,26,32,0,11,26,0,2,64,2,64,32,0,40,2,0,14,1,0,1,11,65,9,33,0,11,208,
        112,26,32,0,11,17,0,2,64,2,64,32,0,14,1,1,0,11,0,11,65,42,11,11,7,1,0,65,4,11,
        1,1];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    let inputs: i32[5] = [0,1,2,3,-1];
    let selected: i32[5] = [10,8,10,5,5];
    let mixed: i32[5] = [2,1,2,3,-1];
    let fallback: i32[5] = [2,0,2,3,-1];
    for pass in 0..2 {
        if pass == 1 { s.quantum = 2; s.poll_interrupt = true; }
        for name,idx in ["select","repeat","mixed","empty","fallback"] {
            let f,_ = wrt::store_instance_export(s,inst,name);
            for input,i in inputs {
                let arg = if idx == 1 { i+1 } else { input as i64 };
                let expected = if idx == 0 { selected[i] } else if idx == 1 { arg as i32 }
                    else if idx == 2 { mixed[i] } else if idx == 3 { if i == 0 { 13 } else { 8 } }
                    else { fallback[i] };
                let out = wrt::invoke_func_with_host(eng,s,f.addr,[wtype::val_i32(arg as i32)]) { kind,id => wtype::err_ok() };
                check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected),name);
            }
            check((eng.fast_fns[idx].entry >= 0) == (idx != 4),"branch table tier");
        }
        let loaded,_ = wrt::store_instance_export(s,inst,"loaded");
        let checked,_ = wrt::store_instance_export(s,inst,"guard");
        let invalid = wrt::invoke_func_with_host(eng,s,checked.addr,[wtype::val_i32(-1)]) { kind,id => wtype::err_ok() };
        check(invalid.err.trap_code == wtype::TrapCode.Unreachable && eng.fast_fns[6].entry >= 0,"default arm trap");
        let valid = wrt::invoke_func_with_host(eng,s,checked.addr,[wtype::val_i32(0)]) { kind,id => wtype::err_ok() };
        check(valid.kind == wrt::OutcomeKind.Returned && s.last_results[valid.results_start] == wtype::val_i32(42),"recover after default trap");
        let oob = wrt::invoke_func_with_host(eng,s,loaded.addr,[wtype::val_i32(65535)]) { kind,id => wtype::err_ok() };
        check(oob.err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"selector load trap");
        for ptr in 0..2 {
            let out = wrt::invoke_func_with_host(eng,s,loaded.addr,[wtype::val_i32((4*ptr) as i32)]) { kind,id => wtype::err_ok() };
            let expected = if ptr == 0 { 9 } else { 4 };
            check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected as i32),"loaded selector");
        }
    }
}

// f(limit) repeatedly adds two to local 1, branching on its comparison
// with the parameter. Check both the chosen tier and the exact fuel charge.
fn metered_limits() {
    fn run(cmp: u8, limit: i32, fuel: u64, registers: bool, result: i32) {
        var pool = wdec::Module {};
        var eng = wrt::Engine {pool: pool,..};
        var cfg = wtype::config_all_phase3();
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = fuel;
        let _ = wrt::engine_init(eng,cfg);
        var s = wrt::Store {};
        wrt::store_init(s,eng);
        let m = compile(eng,[0,97,115,109,1,0,0,0,1,6,1,96,1,127,1,127,3,2,1,0,7,5,1,1,'f',0,0,
            10,23,1,21,1,1,127,3,64,32,1,65,2,106,34,1,32,0,cmp,13,0,11,32,1,11]);
        let inst = instantiate(eng,s,m);
        let f,_ = wrt::store_instance_export(s,inst,"f");
        let out = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(limit)]);
        check((s.fast_regs.len > 0) == registers,"metered loop tier");
        check(s.fuel_remaining == 0,"metered loop charge");
        if result == 0 {
            check(out.err.kind == wtype::ErrorKind.ResourceLimit,"metered loop exhaustion");
        } else {
            check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(result),"metered loop result");
        }
    }
    // Four framing instructions and seven instructions per iteration.
    run(0x49,5,25,true,6);
    run(0x48,5,25,true,6);
    run(0x47,6,25,true,6);
    run(0x48,-1,11,false,2);
    run(0x47,5,25,false,0);
    run(0x49,5,20,false,0);
}

fn sparse_page_conflicts() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // mix writes adjacent unaligned words on page 0, reads a zero on
    // absent page 8, then allocates and overwrites page 4. All three
    // share one slot. Sum the pair, page 4 and the cleared first word.
    let bytes: u8[129] = [0,97,115,109,1,0,0,0,1,6,1,96,1,127,1,127,3,3,2,0,0,5,3,1,0,17,7,7,1,3,109,105,
        120,0,1,10,92,2,4,0,32,0,11,85,0,32,0,65,12,54,2,0,32,0,65,17,54,2,4,32,0,65,0,54,
        2,128,128,32,32,0,40,2,128,128,32,32,0,65,31,54,2,128,128,16,32,0,65,39,54,2,128,128,16,32,0,40,
        2,0,32,0,40,2,4,106,106,32,0,40,2,128,128,16,106,32,0,65,0,54,2,0,32,0,40,2,0,106,16,0,
        11];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    let f,_ = wrt::store_instance_export(s,inst,"mix");
    let out = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(1)]);
    check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(68),"colliding sparse pages");
    check(s.fast_regs.len > 0 && s.mem_pages.len == 2,"register sparse allocation");
}

// pure calls a scalar increment. cycle reaches a load through mutually
// recursive helpers. mixed calls pure alongside a load. wrapped takes a
// conditional memory.size slow path, while writer updates a counter first.
// region contains a closed loop after memory.size. store fuses add/store.
fn sparse_register_calls() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let bytes: u8[261] = [0,97,115,109,1,0,0,0,1,10,2,96,1,127,1,127,96,0,1,127,3,12,11,0,0,0,0,1,0,1,
        0,0,0,0,5,3,1,0,1,6,6,1,127,1,65,0,11,7,60,7,4,112,117,114,101,0,1,5,99,121,
        99,108,101,0,2,5,109,105,120,101,100,0,5,7,119,114,97,112,112,101,100,0,7,6,119,114,105,116,101,114,
        0,8,6,114,101,103,105,111,110,0,9,5,115,116,111,114,101,0,10,10,149,1,11,7,0,32,0,65,1,106,
        11,6,0,32,0,16,0,11,6,0,32,0,16,3,11,17,0,32,0,4,127,32,0,65,1,107,16,2,5,16,
        4,11,11,7,0,65,0,40,2,0,11,12,0,32,0,16,1,65,0,40,2,0,106,11,11,0,35,0,65,1,
        106,36,0,63,0,11,12,0,32,0,4,64,16,6,15,11,35,0,11,21,0,35,0,65,10,106,36,0,32,0,
        4,64,32,0,16,7,15,11,65,10,11,22,0,63,0,26,2,64,3,64,32,0,65,1,107,34,0,13,0,11,
        11,32,0,11,16,0,65,0,32,0,65,3,106,54,2,0,32,0,16,0,11];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    fn verify(name: const u8[:], input: i32, expected: i32, registers: bool) {
        let f,_ = wrt::store_instance_export(s,inst,name);
        s.fast_regs.clear();
        let out = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(input)]);
        check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected),name);
        check((s.fast_regs.len > 0) == registers,name);
    }
    verify("store",39,40,true);
    verify("cycle",3,42,true);
    verify("mixed",5,48,true);
    let pages,ok = wrt::mem_grow(s,0,16);
    check(ok && pages == 1 && !s.mems[0].is_flat0,"migrated memory");
    verify("cycle",3,42,true);
    verify("store",14,15,true);
    verify("pure",4,5,true);
    verify("mixed",6,24,true);
    verify("region",9,0,true);
    verify("wrapped",0,0,true);
    verify("wrapped",1,17,true);
    verify("writer",1,17,true);
    verify("wrapped",0,12,true);
}

// write stores three adjacent words. read returns first - second + third.
// alias replaces the address local with the second word. mixed reads
// the third word from a different memory at the same offset.
fn register_assignments() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // join copies a branch result after the block. In skip one branch
    // jumps past the assignment, so the destination must stay zero.
    // saved and tee hold an older local value on the operand stack.
    let bytes: u8[279] = [0,97,115,109,1,0,0,0,1,15,3,96,1,127,1,127,96,0,1,127,96,1,127,1,126,3,11,10,0,1,0,0,
        0,0,0,0,2,0,5,3,1,0,17,7,50,7,4,106,111,105,110,0,3,4,115,107,105,112,0,4,5,115,97,118,
        101,100,0,5,3,116,101,101,0,6,4,115,108,111,119,0,7,4,119,111,114,100,0,8,4,112,101,101,107,0,9,10,
        181,1,10,4,0,32,0,11,4,0,63,0,11,12,0,32,0,4,64,16,1,15,11,65,5,11,32,1,2,127,2,64,
        2,64,32,0,13,0,65,40,33,1,12,1,11,65,10,33,1,11,32,1,33,2,32,2,16,0,11,32,1,2,127,2,
        64,2,64,32,0,13,0,65,40,33,1,12,1,11,65,10,33,1,32,1,33,2,11,32,2,16,0,11,19,1,2,127,
        32,0,65,17,33,1,32,1,33,0,32,0,106,16,0,11,17,0,32,0,32,0,65,1,106,34,0,106,32,0,106,16,
        0,11,19,1,2,127,65,42,33,1,32,0,16,2,26,32,1,33,2,32,2,11,22,0,32,0,16,0,66,126,62,2,
        0,32,0,52,2,0,32,0,53,2,0,124,11,9,0,32,0,40,2,0,16,0,11];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    fn call(name: const u8[:], input: i32) -> wrt::RunOutcome {
        let f,_ = wrt::store_instance_export(s,inst,name);
        return wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(input)]);
    }
    fn verify(name: const u8[:], input: i32, expected: i32) {
        let out = call(name,input);
        check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected),name);
    }
    verify("join",0,40);
    verify("join",1,10);
    verify("skip",0,0);
    verify("skip",1,10);
    verify("saved",9,26);
    verify("tee",7,23);
    verify("slow",1,42);
    verify("slow",0,42);
    // Unaligned store32 and both load32 extensions cross a sparse page.
    let word = call("word",65535);
    check(word.kind == wrt::OutcomeKind.Returned && s.last_results[word.results_start] == wtype::val_i64(4294967292),"word extensions");
    let end: i32 = 17*65536;
    check(call("word",end-3).err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"store32 range");
    verify("peek",end-4,0);
    check(call("peek",end-3).err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"load range");
    for i in 3..10 { check(eng.fast_fns[i].entry >= 0,"checked register path"); }
}

fn register_results() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // run calls pick, which increments writes and consumes the pair at
    // table[input] as 10*first+second. The last two targets are a guarded
    // call and a null. six forwards a mixed tuple across a conditional exit.
    let bytes: u8[310] = [0,97,115,109,1,0,0,0,1,22,3,96,1,127,2,127,127,96,1,127,1,127,96,1,127,6,127,126,
        125,124,127,127,3,13,12,0,0,0,1,0,1,1,2,2,2,1,1,4,4,1,112,0,6,5,3,1,
        0,17,6,6,1,127,1,65,0,11,7,53,7,5,116,97,98,108,101,1,0,6,119,114,105,116,101,115,
        3,0,3,114,117,110,0,6,3,115,105,120,0,8,6,110,101,115,116,101,100,0,9,4,99,111,112,121,
        0,10,4,108,97,115,116,0,11,9,11,1,0,65,0,11,5,0,1,2,3,4,10,173,1,12,6,0,
        32,0,65,3,11,6,0,32,0,65,5,11,9,0,208,112,26,32,0,63,0,11,4,0,32,0,11,16,
        0,32,0,4,64,32,0,16,2,15,11,65,1,65,2,11,30,1,2,127,35,0,65,1,106,36,0,65,
        8,32,0,17,0,0,33,2,33,1,32,1,65,10,108,32,2,106,11,9,0,32,0,16,5,65,1,106,
        11,31,0,65,127,66,126,67,0,0,192,63,68,0,0,0,0,0,0,0,128,65,4,65,5,32,0,13,
        0,65,1,106,11,6,0,32,0,16,7,11,9,0,208,112,26,32,0,16,8,11,27,0,65,0,65,129,
        132,140,32,54,2,0,32,0,65,0,65,3,252,10,0,0,65,0,40,2,0,11,7,0,32,0,45,0,
        0,11];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    let n,_ = wrt::store_instance_export(s,inst,"writes");
    let table,_ = wrt::store_instance_export(s,inst,"table");
    fn call(name: const u8[:], input: i32) -> wrt::RunOutcome {
        let f,_ = wrt::store_instance_export(s,inst,name);
        return wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(input)]);
    }
    fn verify(name: const u8[:], input: i32, expected: i32) {
        let out = call(name,input);
        check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected),name);
    }
    verify("run",0,84);
    check(eng.fast_fns[6].entry >= 0 && eng.fast_fns[5].entry >= 0 && eng.fast_fns[0].entry >= 0,"register indirect call");
    let replacement,_ = wrt::table_get(s,table.addr,1);
    let err = wrt::table_set(s,table.addr,0,replacement);
    check(wtype::err_is_ok(err),"replace table slot");
    verify("run",0,86);
    verify("run",2,98);
    verify("run",4,98);
    check(eng.fast_fns[4].may_defer && eng.fast_fns[4].entry >= 0,"guarded indirect target");
    check(call("run",3).err.trap_code == wtype::TrapCode.IndirectCallTypeMismatch,"signature mismatch");
    check(call("run",5).err.trap_code == wtype::TrapCode.NullReference,"null table slot");
    check(call("run",-1).err.trap_code == wtype::TrapCode.TableOutOfBounds,"unsigned selector");
    check(s.globals[n.addr].val == wtype::val_i32(7),"never replay a write before an indirect call");
    fn tuple(name: const u8[:], input: i32) {
        let out = call(name,input);
        let i = out.results_start;
        check(out.kind == wrt::OutcomeKind.Returned && out.results_len == 6 &&
            s.last_results[i] == wtype::val_i32(-1) && s.last_results[i+1] == wtype::val_i64(-2) &&
            s.last_results[i+2] == wtype::val_f32_bits(0x3fc00000) &&
            s.last_results[i+3] == wtype::val_f64_bits(0x8000000000000000) &&
            s.last_results[i+4] == wtype::val_i32(4) && s.last_results[i+5] == wtype::val_i32(6-input),name);
    }
    tuple("six",1);
    tuple("nested",0);
    check(eng.fast_fns[8].entry >= 0 && eng.fast_fns[9].entry < 0,"mixed register and interpreted results");
    verify("copy",1,0x03020101);
    check(eng.fast_fns[10].entry >= 0,"register bulk copy");
    check(call("copy",17*65536-2).err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"check whole copy");
    verify("last",17*65536-2,0);
}

fn register_recovery() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_locals = 240;
    cfg.limits.max_call_depth = 100;
    cfg.limits.max_total_locals = 240;
    let _ = wrt::engine_init(eng,cfg);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    // outer writes a global, mid stores across pages, and guard changes
    // its parameter before calling an unsupported ref.null helper.
    let bytes: u8[229] = [0,97,115,109,1,0,0,0,1,6,1,96,1,127,1,127,3,8,7,0,0,0,0,0,0,0,5,3,
        1,0,17,6,6,1,127,1,65,0,11,7,33,5,1,110,3,0,5,111,117,116,101,114,0,3,4,100,
        101,101,112,0,4,3,115,117,109,0,5,4,107,101,112,116,0,6,10,152,1,7,10,0,208,112,26,63,
        0,32,0,106,11,19,0,32,0,4,64,32,0,65,1,106,34,0,16,0,15,11,65,3,11,34,1,1,
        127,65,255,255,3,65,40,54,2,0,2,127,32,0,16,1,33,1,65,255,255,3,40,2,0,32,1,106,
        12,0,11,11,22,1,1,127,35,0,65,1,106,36,0,65,7,33,1,32,0,16,2,32,1,106,11,19,
        1,119,127,32,0,4,127,32,0,65,1,107,16,4,5,65,42,11,11,31,1,2,127,32,0,40,2,0,
        33,1,32,0,40,2,4,33,2,32,0,40,2,8,32,2,106,32,1,106,16,1,11,9,0,65,5,32,
        0,16,1,106,11];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    let n,_ = wrt::store_instance_export(s,inst,"n");
    fn call(name: const u8[:], input: i32) -> wrt::RunOutcome {
        let f,_ = wrt::store_instance_export(s,inst,name);
        return wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(input)]);
    }
    fn verify(name: const u8[:], input: i32, expected: i32) {
        let out = call(name,input);
        check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected),name);
    }
    verify("outer",2,67);
    check(eng.fast_fns[3].entry >= 0 && eng.fast_fns[3].may_defer &&
        s.globals[n.addr].val == wtype::val_i32(1),"resume two callers without replay");
    verify("outer",0,50);
    check(s.globals[n.addr].val == wtype::val_i32(2),"common path after resume");
    verify("kept",1,24);
    // Three unaligned little-endian words sum to 0x12345678. The
    // nonzero path adds one and the current memory size (17 pages).
    wrt::mem_write_u8(s,0,1,0x78);
    wrt::mem_write_u8(s,0,6,0x56);
    wrt::mem_write_u8(s,0,11,0x34);
    wrt::mem_write_u8(s,0,12,0x12);
    verify("sum",1,0x1234568a);
    verify("sum",65535,58);
    verify("sum",65536*8,3);
    check(call("sum",17*65536-8).err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"last word faults");
    // Two 120-slot frames exactly fill the budget, even with temporaries.
    verify("deep",1,42);
    check(eng.fast_fns[4].entry >= 0,"wide register frame");
    check(call("deep",2).err.kind == wtype::ErrorKind.ResourceLimit,"recursive locals limit");
    verify("deep",1,42);
}

fn sparse_field_transfers() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let bytes: u8[189] = [0,97,115,109,1,0,0,0,1,13,2,96,4,127,127,127,127,0,96,1,127,1,127,3,5,4,0,1,1,1,
        5,5,2,0,17,0,1,7,32,4,5,119,114,105,116,101,0,0,4,114,101,97,100,0,1,5,97,108,105,97,
        115,0,2,5,109,105,120,101,100,0,3,10,116,4,23,0,32,0,32,1,54,2,0,32,0,32,2,54,2,4,
        32,0,32,3,54,2,8,11,33,1,3,127,32,0,40,2,0,33,1,32,0,40,2,4,33,2,32,0,40,2,
        8,33,3,32,1,32,2,107,32,3,106,11,27,1,2,127,32,0,40,2,0,33,1,32,0,40,2,4,33,0,
        32,0,40,2,8,33,2,32,2,11,28,1,3,127,32,0,40,2,0,33,1,32,0,40,2,4,33,2,32,0,
        40,66,1,8,33,3,32,3,11];
    let m = compile(eng,bytes);
    let inst = instantiate(eng,s,m);
    let write,_ = wrt::store_instance_export(s,inst,"write");
    fn read(name: const u8[:], at: i32, expected: i32) {
        let f,_ = wrt::store_instance_export(s,inst,name);
        let out = wrt::invoke_func(eng,s,f.addr,[wtype::val_i32(at)]);
        check(out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(expected),name);
    }
    fn put(at: i32, a: i32, b: i32, c: i32) -> wrt::RunOutcome {
        return wrt::invoke_func(eng,s,write.addr,[wtype::val_i32(at),wtype::val_i32(a),wtype::val_i32(b),wtype::val_i32(c)]);
    }
    read("read",1,0);
    check(put(1,0,0,0).kind == wrt::OutcomeKind.Returned && s.mem_pages.len == 0,"sparse zeroes");
    check(put(1,13,91,120).kind == wrt::OutcomeKind.Returned,"unaligned fields");
    read("read",1,42);
    read("mixed",1,0);
    check(put(91,1,2,37).kind == wrt::OutcomeKind.Returned,"indirect address");
    read("alias",1,37);
    check(put(65526,4,8,7).kind == wrt::OutcomeKind.Returned,"split word");
    read("read",65526,3);
    check(put(65528,32,8,9).kind == wrt::OutcomeKind.Returned,"two pages");
    read("read",65528,33);
    let end: i32 = 17*65536;
    check(put(end-12,9,10,11).kind == wrt::OutcomeKind.Returned,"last page");
    let trap = put(end-8,20,50,100);
    check(trap.err.trap_code == wtype::TrapCode.MemoryOutOfBounds,"last field traps");
    read("read",end-12,39);
}

fn main() {
    register_assignments();
    register_results();
    register_recovery();
    sparse_field_transfers();
    sparse_register_calls();
    sparse_page_conflicts();
    metered_limits();
    branch_tables();
    mixed_register_calls();
    old_packed_pages();
    if args().len > 1 { memory_boundaries(); retired_slots(); memory_limits(args()[1]); }
    memory32_limit();
    weak_references();
    young_references();
    packed_storage();
    scoped_objects();
    wide_callback();
    interrupted_recursion();
    exact_imports();
    concrete_references();
    null_families();
    results();
    resource_handles();
    resource_limits();
}

fn raw_ref(s: const wrt::Store&, token: wrt::RootToken) -> wtype::RefVal {
    let v,e = wrt::root_ref(s,token);
    check(succeeded(e),"root reference");
    return v;
}

fn weak_alive(s: const wrt::Store&, handle: wrt::WeakHandle) -> bool {
    let live,e = wrt::weak_live(s,handle);
    check(succeeded(e),"weak handle lookup");
    return live;
}

fn weak_target(s: wrt::Store&, handle: wrt::WeakHandle) -> wtype::RefVal {
    var scope = wrt::RootScope {};
    let token,live,e = wrt::upgrade_weak(s,scope,handle);
    check(succeeded(e),"weak upgrade");
    if !live { return wtype::RefVal {}; }
    let r = raw_ref(s,token);
    check(succeeded(wrt::close_roots(s,scope)),"close upgrade scope");
    return r;
}

fn check_gc(s: wrt::Store&) {
    let _,e = wrt::store_collect(s);
    check(succeeded(e),"successful host collection");
}

fn field_word(eng: const wrt::Engine&, s: wrt::Store&, r: wtype::RefVal, idx: i64) -> u64 {
    var token,e = wrt::gc_root(s,r);
    check(succeeded(e),"root field receiver");
    let field,err = wrt::host_field(eng,s,token,idx);
    check(succeeded(err) && succeeded(wrt::release_root(s,token)),"read field");
    return field.lo;
}

fn weak_references() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    // (struct (field (mut eqref)) (field i32)), (array (mut eqref))
    let m = compile(eng,[0,97,115,109,1,0,0,0,1,10,2,0x5f,2,0x6d,1,0x7f,0,0x5e,0x6d,1]);
    let record,er = wrt::gc_layout(eng,m,0);
    let array,ea = wrt::gc_layout(eng,m,1);
    check(succeeded(er) && succeeded(ea),"weak layouts");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var outer = wrt::RootScope {};
    var inner = wrt::RootScope {};
    let nil = wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.None)));
    fn make(scope: wrt::RootScope&, n: i32, link: wtype::Value) -> wtype::RefVal {
        let t,e = wrt::scope_object(eng,s,scope,record,[link,wtype::val_i32(n)]);
        check(succeeded(e),"weak object");
        return raw_ref(s,t);
    }
    let owner = make(outer,1,nil);
    fn weak(r: wtype::RefVal) -> wrt::WeakHandle {
        let h,e = wrt::weak_ref(s,owner,r);
        check(succeeded(e),"weak create");
        return h;
    }
    fn pair(k: wtype::RefVal, v: wtype::RefVal) -> wrt::WeakHandle {
        let h,e = wrt::insert_ephemeron(s,owner,k,v);
        check(succeeded(e),"ephemeron create");
        return h;
    }
    fn retain(r: wtype::RefVal) -> wrt::RootToken {
        let t,e = wrt::gc_root(s,r);
        check(succeeded(e),"own weak target");
        return t;
    }
    fn drop_inner() {
        check(succeeded(wrt::close_roots(s,inner)),"close weak scope");
    }
    let dead = weak(make(inner,42,nil));
    drop_inner();
    check_gc(s);
    let target = make(inner,99,nil);
    let live = weak(target);
    var owned = retain(target);
    drop_inner();
    for pass in 6 {
        check_gc(s);
        let r = weak_target(s,live);
        check(r == target && field_word(eng,s,r,1) == 99,"retained weak target");
        check(weak_target(s,dead).kind == wtype::RefKind.Null,"no revival on reused weak slot");
    }
    check(succeeded(wrt::release_root(s,owned)),"drop long lived target");
    check_gc(s);
    check(!weak_alive(s,live),"collected weak target");

    let a = make(inner,10,nil);
    let b = make(inner,20,nil);
    let c = make(inner,30,nil);
    let bc = pair(b,c);
    let ab = pair(a,b);
    let wc = weak(c);
    let ck = make(inner,55,nil);
    let cv = make(inner,66,wtype::val_ref(ck));
    let cycle = pair(ck,cv);
    let wk = weak(ck);
    owned = retain(a);
    drop_inner();
    check_gc(s);
    check(!weak_alive(s,cycle) && !weak_alive(s,wk),"collect key reachable only from value");
    check(weak_alive(s,ab) && weak_alive(s,bc) && field_word(eng,s,weak_target(s,wc),1) == 30,"reverse chain");
    check(succeeded(wrt::release_root(s,owned)),"release head");
    check_gc(s);
    check(!weak_alive(s,ab) && !weak_alive(s,bc) && !weak_alive(s,wc),"release chain");

    let k = make(inner,7,nil);
    let ext,ee = wrt::create_owned_extern_ref(s,42,99);
    var boxed = ext.ref_val;
    wrt::convert_extern(boxed,false);
    let held = pair(k,boxed);
    wrt::release_published(s,[ext]);
    owned = retain(k);
    drop_inner();
    var drops: i64 = 0;
    fn collect_resources() {
        let _,e = wrt::store_collect_with_release(s) { id,resource =>
            check(id == 42 && resource == 99,"released resource identity");
            drops += 1;
        };
        check(succeeded(e),"collect externref");
    }
    collect_resources();
    check(succeeded(ee) && weak_alive(s,held) && drops == 0,"ephemeron protects external");
    check(succeeded(wrt::release_root(s,owned)),"release external key");
    collect_resources();
    check(!weak_alive(s,held) && drops == 1,"release external exactly once");

    let table,et = wrt::scope_object(eng,s,outer,array,[nil;4]);
    check(succeeded(et) && succeeded(wrt::register_weak_table(eng,s,table)),"register weak map");
    let key = make(inner,101,nil);
    let v1 = make(inner,202,nil);
    let k2 = make(inner,303,nil);
    let v2 = make(inner,404,nil);
    let entries: wtype::RefVal[4] = [key,v1,k2,v2];
    for r,i in entries { check(succeeded(wrt::host_set_field(eng,s,table,i,wtype::val_ref(r))),"set weak map"); }
    let w1 = weak(v1);
    let w2 = weak(v2);
    owned = retain(key);
    drop_inner();
    fn get(i: i64) -> wtype::RefVal {
        let v,e = wrt::host_field(eng,s,table,i);
        check(succeeded(e),"weak table get");
        return v.ref_val;
    }
    let cap = s.limits.max_gc_mark_work;
    s.limits.max_gc_mark_work = 12;
    let _,limited = wrt::store_collect(s);
    s.limits.max_gc_mark_work = cap;
    check(limited.kind == wtype::ErrorKind.ResourceLimit && get(2) == k2 && weak_alive(s,w2),"failed trace leaves weak map intact");
    for pass in 3 {
        check_gc(s);
        check(get(0) == key && field_word(eng,s,get(1),1) == 202 && weak_target(s,w1) == v1,"live weak map pair");
        check(get(2).kind == wtype::RefKind.Null && get(3).kind == wtype::RefKind.Null && !weak_alive(s,w2),"dead weak map pair");
    }
    check(succeeded(wrt::release_root(s,owned)),"release table key");
    check_gc(s);
    check(get(0).kind == wtype::RefKind.Null && get(1).kind == wtype::RefKind.Null && !weak_alive(s,w1),"clear last pair");

    let imm = wtype::ref_i31(7);
    let _,bad = wrt::weak_ref(s,owner,imm);
    let _,bad_nil = wrt::insert_ephemeron(s,owner,nil.ref_val,imm);
    check(!succeeded(bad) && !succeeded(bad_nil),"reject immediate targets and null keys");
    let raw = make(outer,88,nil);
    let h = pair(raw,nil.ref_val);
    let mismatch,em = wrt::update_ephemeron(s,h,owner,owner,imm);
    let updated,eu = wrt::update_ephemeron(s,h,owner,raw,imm);
    let value,present,ev = wrt::ephemeron_value(s,h);
    check(succeeded(em) && mismatch == wrt::EphemeronUpdate.Mismatch && succeeded(eu)
          && updated == wrt::EphemeronUpdate.Updated && succeeded(ev) && present && value == imm,"match before update");
    var other = wrt::Store {};
    wrt::store_init(other,eng);
    let _,ef = wrt::ephemeron_matches(other,h,owner,raw);
    check(!succeeded(ef) && succeeded(wrt::remove_weak(s,h)),"reject foreign and remove local entry");
    let retired,ex = wrt::update_ephemeron(s,h,owner,raw,imm);
    check(succeeded(ex) && retired == wrt::EphemeronUpdate.Retired,"stale update");
    check(succeeded(wrt::close_roots(s,outer)),"release weak owners");
}

// Original generational_minor_gc_weakmap_ephemeron_and_externref_semantics.
// Use a 128 KiB nursery as in the 256 KiB initial Rust heap.
fn young_references() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    let m = compile(eng,[0,97,115,109,1,0,0,0,1,13,3,0x5f,2,0x7f,1,0x6f,1,0x5e,0x6e,1,0x5e,0x78,1]);
    let record,er = wrt::gc_layout(eng,m,0);
    let array,ea = wrt::gc_layout(eng,m,1);
    let bytes,eb = wrt::gc_layout(eng,m,2);
    check(succeeded(er) && succeeded(ea) && succeeded(eb),"generational layouts");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    check(succeeded(wrt::set_host_nursery(s,128*1024)),"enable host nursery");
    var old = wrt::RootScope {};
    var young = wrt::RootScope {};
    var held = wrt::RootScope {};
    let nil = wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.None)));
    let noext = wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.NoExtern)));
    fn make(scope: wrt::RootScope&, n: i32) -> wtype::RefVal {
        let t,e = wrt::scope_object(eng,s,scope,record,[wtype::val_i32(n),noext]);
        check(succeeded(e),"young object");
        return raw_ref(s,t);
    }
    let ext,e0 = wrt::create_owned_extern_ref(s,1,10);
    let unused,e1 = wrt::create_owned_extern_ref(s,2,20);
    let holder,e2 = wrt::scope_object(eng,s,held,record,[wtype::val_i32(99),ext]);
    check(succeeded(e0) && succeeded(e1) && succeeded(e2),"create resources");
    wrt::release_published(s,[ext,unused]);
    let wm,e3 = wrt::scope_object(eng,s,old,array,[nil;6]);
    check(succeeded(e3) && succeeded(wrt::register_weak_table(eng,s,wm)),"generational map");
    let owner = make(old,1);
    let key = make(old,2);
    var drops: u64 = 0;
    fn major() {
        let _,e = wrt::store_collect_with_release(s) { id,resource =>
            check(id*10 == resource,"major release identity");
            drops += resource;
        };
        check(succeeded(e),"major collection");
    }
    major();
    check(drops == 20 && s.gc_major_count == 1,"promote old generation");
    let old_value = make(young,777);
    let young_key = make(held,888);
    let young_value = make(young,889);
    let dead_key = make(young,666);
    let dead_value = make(young,667);
    let via_edge = make(young,555);
    let entries: wtype::RefVal[6] = [key,old_value,young_key,young_value,dead_key,dead_value];
    for r,i in entries { check(succeeded(wrt::host_set_field(eng,s,wm,i,wtype::val_ref(r))),"old map young values"); }
    let live,el = wrt::insert_ephemeron(s,owner,key,via_edge);
    let dead,ed = wrt::insert_ephemeron(s,owner,dead_key,dead_value);
    let wl,ew = wrt::weak_ref(s,owner,young_key);
    let wd,ex = wrt::weak_ref(s,owner,dead_key);
    check(succeeded(el) && succeeded(ed) && succeeded(ew) && succeeded(ex),"register young references");
    check(succeeded(wrt::close_roots(s,young)),"release temporary young roots");
    var data: u8[>..] = [];
    data.resize(24*1024,3);
    for pass in 12 {
        let _,e = wrt::scope_i8_array(eng,s,young,bytes,data);
        check(succeeded(e) && succeeded(wrt::close_roots(s,young)),"short lived packed array");
    }
    check(s.gc_minor_count >= 2 && s.gc_major_count == 1 && drops == 20 && wrt::external_valid(s,ext.ref_val),"minor collections only");
    fn get(i: i64) -> wtype::RefVal {
        let v,e = wrt::host_field(eng,s,wm,i);
        check(succeeded(e),"generational table get");
        return v.ref_val;
    }
    check(field_word(eng,s,get(1),0) == 777 && field_word(eng,s,get(3),0) == 889,"old and young keys");
    check(get(4).kind == wtype::RefKind.Null && get(5).kind == wtype::RefKind.Null,"clear young pair");
    let ev,present,ee = wrt::ephemeron_value(s,live);
    check(succeeded(ee) && present && field_word(eng,s,ev,0) == 555 && !weak_alive(s,dead),"minor ephemerons");
    check(weak_target(s,wl) == young_key && weak_target(s,wd).kind == wtype::RefKind.Null,"minor weak targets");
    let promoted = raw_ref(s,holder);
    check(succeeded(wrt::close_roots(s,held)),"release old holder");
    let _,em = wrt::store_collect_minor(s);
    check(succeeded(em) && succeeded(wrt::gc_check(s,promoted)) && weak_alive(s,wl),"unrooted old objects survive minor");
    major();
    check(drops == 30 && !weak_alive(s,wl) && !succeeded(wrt::gc_check(s,promoted)),"major releases old generation");
    check(succeeded(wrt::close_roots(s,old)),"close old roots");
}

fn packed_storage() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var config = wtype::config_all_phase3();
    config.limits.max_gc_bytes = 3*1024*1024*1024;
    config.limits.max_table_elements = 0xffffffff;
    let _ = wrt::engine_init(eng,config);
    // (array (mut i8)) with an edit function spanning the page boundary.
    // Fill [4092,4102), init_data "ABC" at 4094, copy it one byte to
    // the right, set byte 4093 to 20, and return byte 4096.
    let m = compile(eng,[0,97,115,109,1,0,0,0,1,10,2,94,120,1,96,1,100,0,1,127,3,2,1,1,7,8,1,4,101,100,105,116,0,0,
        12,1,1,10,64,1,62,0,32,0,65,252,31,65,255,1,65,10,251,16,0,32,0,65,254,31,65,0,65,3,251,18,0,0,
        32,0,65,255,31,32,0,65,254,31,65,3,251,17,0,0,32,0,65,253,31,65,20,251,14,0,32,0,65,128,32,251,13,
        0,11,11,6,1,1,3,65,66,67]);
    let layout,el = wrt::gc_layout(eng,m,0);
    check(succeeded(el),"packed layout");
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst = instantiate(eng,s,m);
    var scope = wrt::RootScope {};
    fn alloc(n: i64, v: u8) -> wrt::RootToken {
        let t,e = wrt::scope_i8_fill(eng,s,scope,layout,n,v);
        check(succeeded(e),"allocate packed array");
        let o,eo = wrt::rooted_object(eng,s,t);
        check(succeeded(eo) && o.fields_len == n,"packed array length");
        return t;
    }
    fn get(t: wrt::RootToken, i: i64) -> u64 {
        let v,e = wrt::host_field(eng,s,t,i);
        check(succeeded(e),"packed array read");
        return v.lo;
    }
    fn raw(t: wrt::RootToken) -> u32 {
        let o,e = wrt::rooted_object(eng,s,t);
        let r,err = wrt::byte_from_raw(s,o.byte_handle);
        check(succeeded(e) && o.byte_handle != 0 && (o.byte_handle&1) == 0
            && succeeded(err) && r == raw_ref(s,t),"compressed handle round trip");
        return o.byte_handle;
    }
    fn close() { check(succeeded(wrt::close_roots(s,scope)),"close packed scope"); }
    check(succeeded(wrt::set_host_nursery(s,1024*1024)),"packed nursery");
    // A nonzero byte at the end of one page, a hole, and a padded tail.
    var input: u8[>..] = [];
    input.resize(8195,0);
    input[4095] = 17;
    input[8194] = 42;
    let packed,loaded = wrt::scope_i8_array(eng,s,scope,layout,input,true);
    check(succeeded(loaded) && s.byte_data.len == 8192,"skip untouched middle page");
    input.resize(8200,0);
    var output: u8[>..] = [];
    output.resize(input.len,0xff);
    check(succeeded(wrt::copy_to_i8_slice(eng,s,packed,output)) && output == input,"sparse padded copy");
    close();
    check_gc(s);
    let n: i64 = 2147483664;
    let big = alloc(n,0);
    let before = raw(big);
    check(succeeded(wrt::host_set_field(eng,s,big,16,wtype::val_i32(0x5a)))
        && succeeded(wrt::host_set_field(eng,s,big,n-1,wtype::val_i32(0xa5))),"write either side of 2 GiB");
    let small = alloc(64,0x33);
    let small_before = raw(small);
    for pass in 2 {
        if pass == 1 { check_gc(s); }
        check(get(big,16) == 0x5a && get(big,n-1) == 0xa5 && get(big,0) == 0 && get(big,15) == 0
            && get(big,17) == 0 && get(big,1073741824) == 0 && get(big,n-2) == 0,"sparse bytes across 2 GiB");
    }
    check(raw(big) == before && ((raw(small)^small_before)&0x80000000) != 0 && get(small,63) == 0x33,"pin large and promote small");
    let _,stale = wrt::byte_from_raw(s,small_before);
    check(!succeeded(stale),"retire nursery handle");
    let result = wrt::invoke_func(eng,s,wrt::store_inst_func(s,inst,0),[wtype::val_ref(raw_ref(s,big))]);
    check(result.kind == wrt::OutcomeKind.Returned && s.last_results[result.results_start].lo == 66
        && get(big,4092) == 255 && get(big,4093) == 20 && get(big,4094) == 65 && get(big,4095) == 65
        && get(big,4097) == 67 && get(big,4098) == 255,"guest fill, init, overlapping copy, set and get");
    close();
    check_gc(s);
    wrt::reclaim_inactive_gc_space(s);
    check(s.gc_bytes == 0 && s.byte_data.len == 0,"reclaim oversized payload");
    s.limits.max_gc_bytes = 16*1024*1024;
    check(succeeded(wrt::set_host_nursery(s,128*1024)),"bounded nursery");
    // Rust checks the total collection count. Large objects in this
    // workload now exercise the old-generation collector specifically.
    let initial = s.gc_major_count;
    for pass in 200 { let _ = alloc(32*1024,7); close(); }
    check(s.gc_major_count-initial >= 10 && s.byte_data.len <= 256*1024,"bounded short lived arrays");
    let burst = alloc(4*1024*1024,9);
    check(get(burst,4*1024*1024-1) == 9,"burst");
    close();
    check_gc(s);
    check_gc(s);
    let after = s.gc_major_count;
    for pass in 40 { let _ = alloc(32*1024,1); close(); }
    check(s.gc_major_count > after && s.byte_data.len <= 256*1024,"shrink after burst");

    check_gc(s);
    check(succeeded(wrt::set_host_nursery(s,1024*1024)),"warm nursery");
    let warm = s.gc_major_count;
    for pass in 40 {
        let dirty = alloc(256*1024,0x5a);
        check(get(dirty,123456) == 0x5a,"dirty pages");
        close();
    }
    check(s.gc_major_count-warm >= 3,"warm collections");
    let lengths: i64[2] = [1500000,3000000];
    for length in lengths {
        let zero = alloc(length,0);
        var buf: u8[>..] = [];
        buf.resize(length,255);
        check(succeeded(wrt::copy_to_i8_slice(eng,s,zero,buf)),"bulk zero read");
        for b in buf { check(b == 0,"fresh and reused bytes are zero"); }
        close();
    }
    check_gc(s);
    var held = wrt::RootScope {};
    let _,ek = wrt::scope_i8_fill(eng,s,held,layout,4096,0x3c);
    check(succeeded(ek),"hold small array");
    for pass in 16 { let _ = alloc(256*1024,0x77); close(); }
    check(succeeded(wrt::close_roots(s,held)),"release temporary array");
    let token = alloc(8192,0x55);
    var kept,e = wrt::clone_root(s,token);
    check(succeeded(e),"retain survivor");
    close();
    check_gc(s);
    wrt::reclaim_inactive_gc_space(s);
    wrt::reclaim_inactive_gc_space(s);
    check(s.byte_data.len == 8192,"only live pages remain");
    for pass in 20 { let _ = alloc(256*1024,0x11); close(); }
    check_gc(s);
    let obj,eo = wrt::rooted_object(eng,s,kept);
    check(succeeded(eo) && obj.fields_len == 8192 && get(kept,0) == 0x55 && get(kept,8191) == 0x55,"survivor after reclaim");
    check(succeeded(wrt::release_root(s,kept)),"release survivor");
}

// wave2_runtime.rs: mark_sweep_old_gen_reuses_holes_in_place_above_heap_cap_without_2x_rss
fn old_packed_pages() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let cap: i64 = 1024*1024;
    var cfg = wtype::config_all_phase3();
    cfg.limits.max_gc_bytes = cap;
    let _ = wrt::engine_init(eng,cfg);
    let module = compile(eng,[0,97,115,109,1,0,0,0,1,4,1,94,120,1]);
    let layout,el = wrt::gc_layout(eng,module,0);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    check(succeeded(el) && succeeded(wrt::set_host_nursery(s,128*1024)),"old page heap");
    fn keep(n: i64, v: u8) -> wrt::RootToken {
        var scope = wrt::RootScope {};
        let temp,et = wrt::scope_i8_fill(eng,s,scope,layout,n,v);
        let token,ek = wrt::clone_root(s,temp);
        check(succeeded(et) && succeeded(ek) && succeeded(wrt::close_roots(s,scope)),"retain old array");
        let o,eo = wrt::rooted_object(eng,s,token);
        check(succeeded(eo) && (o.byte_handle&wrt::BYTE_YOUNG) == 0,"direct to old space");
        return token;
    }
    fn verify(token: wrt::RootToken, n: i64, fill: i64) {
        let v,ev = wrt::host_field(eng,s,token,0);
        let w,ew = wrt::host_field(eng,s,token,n-1);
        check(succeeded(ev) && succeeded(ew) && v.lo == (fill as u64) && w.lo == (fill as u64),"old array contents");
    }
    var high_water: i64 = 0;
    var slots: wrt::RootToken[>..] = [];
    slots.resize(8,wrt::RootToken {});
    var sentinel = wrt::RootToken {};
    for wave in 32 {
        for i in 8 {
            if (i&1) == (wave&1) && wave >= 2 { check(succeeded(wrt::release_root(s,slots[i])),"release half wave"); }
        }
        if wave == 2 {
            high_water = s.byte_data.len;
            check_gc(s);
            check(s.byte_free.len*wrt::BYTE_PAGE >= 256*1024,"old interior holes");
        }
        for i in 8 {
            if (i&1) == (wave&1) { slots[i] = keep(64*1024,((wave*7+i)&127) as u8); }
        }
        if wave == 0 { sentinel = keep(40*1024,126); }
        if wave == 2 { check(s.byte_data.len == high_water,"reuse all interior pages before growth"); }
        check(s.byte_data.len <= cap+64*1024,"old committed page bound");
    }
    verify(sentinel,40*1024,126);
    for token,i in slots { verify(token,64*1024,((30+(i&1))*7+i)&127); }
}
