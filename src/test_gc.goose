import std;
import os;
import types.types;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.host;
import runtime.gc;
import runtime.packed;
import runtime.externals;
import conformance.workers;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("gc: ", label); exit(1); }
}

fn object(s: wrt::Store&, fields: const wtype::Value[:], desc: wtype::RefVal = wtype::RefVal {}) -> wtype::RefVal {
    let v, err = wrt::gc_allocate(s, 0, 0, false, fields, desc.kind != wtype::RefKind.Null, desc);
    if !wtype::err_is_ok(err) { print("alloc: ", err.msg); exit(1); }
    return v;
}

fn root(s: wrt::Store&, r: wtype::RefVal) -> wrt::RootToken {
    let token, err = wrt::gc_root(s, r);
    require(wtype::err_is_ok(err), "root");
    return token;
}

fn release(s: wrt::Store&, token: wrt::RootToken&) {
    let e = wrt::release_root(s, token);
    require(wtype::err_is_ok(e), "release");
}

fn collect(s: wrt::Store&, live: i64, reclaimed: i64) {
    let stats, e = wrt::store_collect(s);
    if !wtype::err_is_ok(e) || stats.live != live || stats.reclaimed != reclaimed {
        print("collect expected ", live, "/", reclaimed, " got ", stats.live, "/", stats.reclaimed, " ", e.msg); exit(1);
    }
}

fn cycles(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let x = object(s, [wtype::val_i32(1)]);
    let y = object(s, [wtype::val_ref(x)]);
    s.gc_vals[0] = wtype::val_ref(y);
    var t = root(s, x);
    collect(s, 2, 0);
    release(s, t);
    collect(s, 0, 2);
    let z = object(s, [wtype::val_i32(7)]);
    require(z.idx == y.idx && z.gen != y.gen && wrt::gc_check(s, y).kind == wtype::ErrorKind.Host, "stale after slot reuse");
    let _, bad = wrt::gc_alloc_array(s, 0, 0, [wtype::val_ref(x)]);
    require(bad.kind == wtype::ErrorKind.Host && s.gc_order.len == 1, "stale field");
    var other = wrt::Store {};
    wrt::store_init(other, eng);
    require(wrt::gc_check(other, z).kind == wtype::ErrorKind.Host, "foreign reference");
    let first = object(s, [wtype::val_i32(8), wtype::val_i32(9)]);
    var keep = root(s, first);
    collect(s, 1, 1);
    require(s.gc_objs[first.idx].fields_start == 0 && s.gc_vals[1] == wtype::val_i32(9), "compaction in allocation order");
    release(s, keep);
    collect(s, 0, 1);
}

fn descriptors(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let empty: wtype::Value[>..] = [];
    let meta = object(s, [wtype::val_i32(0)]);
    let desc = object(s, empty, meta);
    let a = object(s, empty, desc);
    let b = object(s, empty, desc);
    s.gc_vals[0] = wtype::val_ref(a);
    var ta = root(s, a);
    var tb = root(s, b);
    var clone, err = wrt::clone_root(s, tb);
    require(wtype::err_is_ok(err), "clone");
    collect(s, 4, 0);
    release(s, tb);
    release(s, ta);
    collect(s, 4, 0);
    require(wrt::descriptor_matches(s, a, desc) && wrt::descriptor_matches(s, b, desc), "shared descriptor");
    release(s, clone);
    collect(s, 0, 4);
}

fn guest_bytes(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let bytes = wtype::StorageType { kind: wtype::StorageKind.I8, .. };
    let n: i64 = 8195;
    let cost = wrt::GC_HEADER+n*wrt::GC_FIELD;
    s.limits.max_gc_bytes = cost*2;
    let _,dead = wrt::new_guest_array(s,0,0,n,bytes,wtype::val_i32(42),[]);
    let r,e = wrt::new_guest_array(s,0,0,n,bytes,wtype::val_i32(256),[]);
    require(wtype::err_is_ok(dead) && wtype::err_is_ok(e),"allocate packed guest arrays");
    var token = root(s,r);
    let obj = s.gc_objs[r.idx];
    require(obj.byte_handle == wrt::BYTE_GUEST && s.gc_vals.len == 0 && s.byte_pages.len == 6
        && s.byte_pages[3] < 0 && s.byte_pages[5] < 0,"sparse zero pages");
    wrt::fill_bytes(s,obj,4095,3,77);
    let _,limit = wrt::new_guest_array(s,0,0,n,bytes,wtype::val_i32(0),[]);
    require(limit.kind == wtype::ErrorKind.ResourceLimit && s.gc_bytes == cost*2,"guest byte budget");
    let stats,err = wrt::store_collect_minor(s);
    require(wtype::err_is_ok(err) && stats.reclaimed == 1 && s.gc_bytes == cost
        && s.byte_old.len == 0 && s.byte_young.len == 0,"guest bytes in minor collection");
    wrt::reclaim_inactive_gc_space(s);
    let moved = s.gc_objs[r.idx];
    require(moved.fields_start == 0 && wrt::array_read(s,moved,4094).lo == 0
        && wrt::array_read(s,moved,4095).lo == 77 && wrt::array_read(s,moved,4097).lo == 77
        && wrt::array_read(s,moved,4098).lo == 0,"packed compaction");
    collect(s,1,0);
    require(s.gc_bytes == cost,"full collection retained byte charge");
    release(s,token);
    collect(s,0,1);
    require(s.gc_bytes == 0 && s.byte_pages.len == 0,"released guest bytes");
}

fn repeated_references(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let child = object(s,[]);
    let value = wtype::val_ref(child);
    let any = wtype::RefType { heap: wtype::heap_abstract(wtype::HeapKind.Any), .. };
    let refs = wtype::StorageType { val_type: wtype::vt_ref(any), .. };
    let cost = wrt::GC_HEADER + 257*wrt::GC_FIELD;
    s.limits.max_gc_bytes = s.gc_bytes + cost - 1;
    let _,limit = wrt::new_guest_array(s,0,0,257,refs,value,[]);
    require(limit.kind == wtype::ErrorKind.ResourceLimit && s.gc_vals.len == 0,"charge every repeated slot");
    s.limits.max_gc_bytes += 1;
    let array,err = wrt::new_guest_array(s,0,0,257,refs,value,[]);
    require(wtype::err_is_ok(err) && s.gc_bytes == s.limits.max_gc_bytes,"exact repeated array budget");
    var token = root(s,array);
    collect(s,2,0);
    require(s.gc_vals.len == 257 && s.gc_vals[0] == value && s.gc_vals[256] == value,"retain repeated child");
    release(s,token);
    collect(s,0,2);
    let _,stale = wrt::new_guest_array(s,0,0,257,refs,value,[]);
    require(stale.kind == wtype::ErrorKind.Host && s.gc_bytes == 0,"reject stale initializer before allocation");
    let empty,ok = wrt::new_guest_array(s,0,0,0,refs,value,[]);
    require(wtype::err_is_ok(ok) && s.gc_objs[empty.idx].fields_len == 0,"zero length stores no references");
}

fn numeric_arrays(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let _ = object(s,[wtype::val_i32(0)]);
    let a,e = wrt::new_guest_array(s,0,0,128,wtype::StorageType {},wtype::val_u32(42),[]);
    require(wtype::err_is_ok(e) && s.gc_objs[a.idx].numeric_array,"numeric backing");
    var token = root(s,a);
    s.limits.max_gc_mark_work = 129;
    let _,limit = wrt::store_collect(s);
    require(limit.kind == wtype::ErrorKind.ResourceLimit && s.gc_vals.len == 129,"charge untraced fields");
    s.limits.max_gc_mark_work = 130;
    collect(s,1,1);
    require(s.gc_objs[a.idx].fields_start == 0 && s.gc_vals[0].lo == 42 && s.gc_vals[127].lo == 42,"overlapping compaction");

    // Raw copies can introduce a reference even though typed guest writes cannot.
    s.limits.max_gc_mark_work = 256;
    let child = object(s,[]);
    let source = object(s,[wtype::val_ref(child)]);
    let copy = wrt::gc_copy_fields(s,source,0,1,a,127,128);
    require(wtype::err_is_ok(copy) && !s.gc_objs[a.idx].numeric_array,"scan untyped copies");
    collect(s,2,1);
    require(wrt::gc_check(s,child).kind == wtype::ErrorKind.None,"copied reference stays live");
    release(s,token);
    collect(s,0,2);
}

fn budgets(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var fields: wtype::Value[>..] = [];
    fields.resize(16, wtype::val_i32(7));
    s.limits.max_gc_bytes = 592;
    let x = object(s, fields);
    require(s.gc_bytes == 592, "16-field charge");
    let _, failed = wrt::gc_alloc_array(s, 0, 0, fields);
    require(failed.kind == wtype::ErrorKind.ResourceLimit && s.gc_bytes == 592, "allocation failure");
    var token = root(s, x);
    collect(s, 1, 0);
    release(s, token);
    collect(s, 0, 1);
    require(s.gc_bytes == 0 && s.gc_vals.len == 0, "return charge");
    s.limits.max_gc_bytes = 8192;
    s.limits.max_store_objects = 1;
    var child = object(s, fields);
    let _, count = wrt::gc_alloc_array(s, 0, 0, fields);
    require(count.kind == wtype::ErrorKind.ResourceLimit && s.gc_order.len == 1, "live count");
    s.limits.max_store_objects = 3;
    child.external = true;
    fields.clear();
    fields.resize(32, wtype::val_ref(child));
    let parent = object(s, fields);
    var keep = root(s, parent);
    let dead = object(s, fields);
    s.limits.max_gc_mark_work = 2;
    let _, low = wrt::store_collect(s);
    require(low.kind == wtype::ErrorKind.ResourceLimit && s.gc_order.len == 3 && s.gc_objs[dead.idx].alive, "failed mark cannot sweep");
    s.limits.max_gc_mark_work = 100;
    collect(s, 2, 1);
    for _ in 10 {
        collect(s, 2, 0);
        require(s.gc_vals[s.gc_objs[parent.idx].fields_start].ref_val == child, "externalized identity");
    }
    release(s, keep);
    collect(s, 0, 2);
}

fn deep_chain(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var v = wtype::val_i32(3);
    for _ in 50000 { v = wtype::val_ref(object(s, [v])); }
    var token = root(s, v.ref_val);
    collect(s, 50000, 0);
    release(s, token);
    collect(s, 0, 50000);
}

fn copies(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let a = object(s, [wtype::val_i32(1), wtype::val_i32(2), wtype::val_i32(3), wtype::val_i32(4)]);
    let b = object(s, [wtype::val_i32(10), wtype::val_i32(20), wtype::val_i32(30), wtype::val_i32(40)]);
    for j in 2 {
        let dst = if j == 0 { a } else { b };
        require(wrt::gc_copy_fields(s, a, 0, 2, dst, 2, 3).kind == wtype::ErrorKind.Trap, "length mismatch");
        require(wrt::gc_copy_fields(s, a, 0, 5, dst, 0, 5).kind == wtype::ErrorKind.Trap, "source bounds");
        require(wrt::gc_copy_fields(s, a, 2, 1, dst, 0, 0).kind == wtype::ErrorKind.Trap, "inverted range");
        require(wrt::gc_copy_fields(s, a, 0, 2, dst, 3, 5).kind == wtype::ErrorKind.Trap, "target bounds");
    }
    for i in 4 {
        require(s.gc_vals[i] == wtype::val_i32((i + 1) as i32) && s.gc_vals[i + 4] == wtype::val_i32(((i + 1) * 10) as i32), "unchanged on failure");
    }
    require(wrt::gc_copy_fields(s, a, 0, 3, a, 1, 4).kind == wtype::ErrorKind.None, "overlap");
    require(wrt::gc_copy_fields(s, a, 1, 4, b, 0, 3).kind == wtype::ErrorKind.None, "distinct");
    for i in 3 {
        require(s.gc_vals[i + 1] == wtype::val_i32((i + 1) as i32) && s.gc_vals[i + 4] == s.gc_vals[i + 1], "copied fields");
    }
    require(s.gc_vals[7] == wtype::val_i32(40), "suffix");
}

fn providers(eng: const wrt::Engine&) {
    let rt = wtype::RefType { heap: wtype::heap_abstract(wtype::HeapKind.Any), .. };
    let nullval = wtype::val_ref(wtype::ref_null(rt.heap));
    for n in 6 {
        var s = wrt::Store {};
        wrt::store_init(s, eng);
        let v = wtype::val_ref(object(s, [wtype::val_i32(1)]));
        var h = wrt::HostHandle {};
        var token = wrt::RootToken {};
        if n == 0 {
            let g, err = wrt::store_create_global(eng, s, wtype::GlobalType { value: wtype::vt_ref(rt), mutable: true }, v);
            require(wtype::err_is_ok(err), "global root");
            h = g;
        } else if n == 1 {
            let t, err = wrt::store_create_table(s, wtype::TableType { limits: wtype::Limits { min: 1, .. }, element: rt, .. });
            require(wtype::err_is_ok(err) && wrt::store_write_table(eng, s, t, 0, v).kind == wtype::ErrorKind.None, "table root");
            h = t;
        } else if n == 2 { s.active_roots.push(v); }
        else if n == 3 { wrt::publish_value(s, v); }
        else if n == 4 {
            s.elems.push(wrt::ElemInst { ref_type: rt, len: 1, .. });
            s.elem_vals.push(v.ref_val);
        } else {
            let t, err = wrt::root_value(s, v);
            require(wtype::err_is_ok(err), "value root");
            token = t;
        }
        collect(s, 1, 0);
        if n == 0 { require(wrt::store_set_global(eng, s, h, nullval).kind == wtype::ErrorKind.None, "clear global"); }
        else if n == 1 { require(wrt::store_write_table(eng, s, h, 0, nullval).kind == wtype::ErrorKind.None, "clear table"); }
        else if n == 2 { let _ = s.active_roots.pop(); }
        else if n == 3 { wrt::release_published(s, [v]); }
        else if n == 4 { s.elems[0].dropped = true; }
        else { release(s, token); }
        collect(s, 0, 1);
    }
}

fn exceptions(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let rt = wtype::RefType { heap: wtype::heap_abstract(wtype::HeapKind.Any), .. };
    let empty: wtype::ValType[>..] = [];
    let tag, err = wrt::store_create_tag(s, [wtype::vt_ref(rt)], empty);
    require(wtype::err_is_ok(err), "create tag");
    let _, bad = wrt::store_create_exception(eng, s, tag, [wtype::val_i32(0)]);
    require(bad.kind == wtype::ErrorKind.Host, "tag payload validation");
    var previous = wtype::RefVal {};
    for i in 3 {
        let v = wtype::val_ref(object(s, [wtype::val_i32(0)]));
        let ex, new_err = wrt::store_create_exception(eng, s, tag, [v]);
        require(wtype::err_is_ok(new_err), "allocate exception");
        if i > 0 {
            require(ex.idx == previous.idx && ex.gen != previous.gen, "exception slot reuse");
            let _,expired = wrt::store_exception_tag(s,previous);
            require(expired.kind == wtype::ErrorKind.Host, "exception generation after reuse");
        }
        var values: wtype::Value[>..] = [];
        let read = wrt::store_exception_payload(s, ex, values);
        require(wtype::err_is_ok(read) && values.len == 1 && values[0] == v, "exception payload");
        if i < 2 { s.gc_vals[0] = wtype::val_ref(ex); }
        if i == 2 { collect(s, 1, 0); }
        wrt::release_published(s, [wtype::val_ref(ex)]);
        if i == 1 {
            var t = root(s, v.ref_val);
            collect(s, 1, 0);
            let kept, ok = wrt::store_exception_tag(s, ex);
            require(wtype::err_is_ok(ok) && kept == tag, "rooted cycle");
            release(s, t);
        }
        collect(s, 0, 1);
        let _, stale = wrt::store_exception_tag(s, ex);
        require(stale.kind == wtype::ErrorKind.Host, "unreachable exception");
        previous = ex;
    }
}

fn reentrant(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let v = wtype::val_ref(object(s, [wtype::val_i32(3)]));
    let params: wtype::ValType[1] = [wtype::vt_ref(wtype::RefType { heap: wtype::heap_abstract(wtype::HeapKind.Any), .. })];
    let inner, e1 = wrt::store_create_host_func(eng, s, 0, 1, params, params);
    let outer, e2 = wrt::store_create_host_func(eng, s, 0, 2, params, params);
    require(wtype::err_is_ok(e1) && wtype::err_is_ok(e2), "host callbacks");
    let returned = wrt::invoke_func_with_host(eng, s, outer, [v]) { k, id =>
        require(k == 0 && id == 2, "outer");
        let arg = s.stack.pop();
        let nested = wrt::invoke_func_with_host(eng, s, inner, [arg]) { k2, id2 =>
            require(k2 == 0 && id2 == 1, "inner");
            let input = s.stack.pop();
            collect(s, 1, 0);
            s.stack.push(input);
            wtype::err_ok()
        };
        require(nested.kind == wrt::OutcomeKind.Returned, "nested host return");
        collect(s, 1, 0);
        let result = s.last_results[nested.results_start];
        wrt::release_published(s, [result]);
        s.stack.push(result);
        wtype::err_ok()
    };
    require(returned.kind == wrt::OutcomeKind.Returned && s.last_results[returned.results_start] == v, "outer result");
    collect(s, 1, 0);
    wrt::release_published(s, [v]);
    collect(s, 0, 1);
}

fn forced(eng: wrt::Engine&, path: const u8[:]) {
    var raw: u8[>..] = [];
    require(read_file(path, raw), "read T163");
    let mid, ec = wrt::engine_compile_module(eng, raw);
    require(wtype::err_is_ok(ec), "compile T163");
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    let empty: wtype::ValType[>..] = [];
    let add = wrt::store_add_host_func(eng, s, "env", "collect", 0, 1, empty, empty);
    require(wtype::err_is_ok(add), "bind collector");
    let inst, ei = wrt::instantiate_module(eng, s, mid);
    require(wtype::err_is_ok(ei), "link T163");
    let f, ok = wrt::store_instance_export(s, inst, "run");
    require(ok, "T163 export");
    let argv: wtype::Value[>..] = [];
    // Rust v0.15.0 x64 charges successively for the initial continuation,
    // descriptor, object and captured continuation. Reuse this same instance.
    let caps: i64[9] = [79, 80, 191, 192, 303, 304, 415, 416, 417];
    let reclaimed: i64[9] = [0, 1, 1, 2, 2, 3, 3, 3, 3];
    for i in caps.len {
        s.limits.max_gc_bytes = caps[i];
        var collected = false;
        let out = wrt::invoke_func_with_host(eng, s, f.addr, argv) { k, id =>
            require(k == 0 && id == 1, "collector callback");
            require(s.gc_bytes == 416, "T163 charge before collection");
            collect(s, 3, 1);
            require(s.gc_bytes == 336, "T163 charge after collection");
            collected = true;
            wtype::err_ok()
        };
        if caps[i] < 416 {
            require(!collected && out.kind == wrt::OutcomeKind.Error && out.err.kind == wtype::ErrorKind.ResourceLimit
                && out.err.msg == "guest heap byte budget exceeded", "capture or allocation exceeds byte limit");
        } else {
            require(collected && out.kind == wrt::OutcomeKind.Returned && s.last_results[out.results_start] == wtype::val_i32(77),
                "descriptor across capture and collection");
        }
        collect(s, 0, reclaimed[i]);
        require(s.gc_bytes == 0 && s.cont_vals.len == 0 && s.cont_frames.len == 0 && s.cont_labels.len == 0,
            "release captured buffers");
    }
    require(s.conts.len == 2, "continuation slot reuse");
}

fn owned_external(eng: wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var drops: i64 = 0;
    fn sweep() {
        let _, err = wrt::store_collect_with_release(s) { id, resource =>
            require(id == 9 && resource == 1007, "owned resource identity");
            drops += 1;
        };
        require(wtype::err_is_ok(err), "external sweep");
    }
    let old, err = wrt::create_owned_extern_ref(s, 9, 1007);
    require(wtype::err_is_ok(err), "external creation");
    let _, duplicate = wrt::create_owned_extern_ref(s, 9, 555);
    require(duplicate.kind == wtype::ErrorKind.Host, "ownership collision");
    sweep();
    require(drops == 0, "external rooted by publication");
    var token, e = wrt::root_value(s, old);
    var clone, ec = wrt::clone_root(s, token);
    require(wtype::err_is_ok(e) && wtype::err_is_ok(ec), "external root");
    wrt::release_published(s, [old]);
    sweep();
    release(s, token);
    sweep();
    require(drops == 0, "external rooted by clone");
    release(s, clone);
    sweep();
    require(drops == 1 && !wrt::external_valid(s, old.ref_val), "retire external");
    let current, en = wrt::create_extern_ref(s, 9);
    require(wtype::err_is_ok(en) && current != old && wrt::external_valid(s, current.ref_val), "reused identity");
    let _, stale = wrt::root_value(s, old);
    require(stale.kind == wtype::ErrorKind.Host, "stale external");
    var internal = current;
    wrt::convert_extern(internal.ref_val, false);
    let id, found, ok = wrt::extern_identity(s, internal);
    require(found && wtype::err_is_ok(ok) && id == 9, "preserve internal identity");
    require(wrt::ref_matches_heap_runtime(eng, s, -1, internal.ref_val, false, wtype::heap_abstract(wtype::HeapKind.Any)), "internal host is any");
    require(!wrt::ref_matches_heap_runtime(eng, s, -1, internal.ref_val, false, wtype::heap_abstract(wtype::HeapKind.Eq)), "internal host is not eq");
    let parent = object(s, [internal]);
    var keep = root(s, parent);
    wrt::release_published(s, [current]);
    sweep();
    require(wrt::external_valid(s, internal.ref_val), "heap field preserves internal resource");
    release(s, keep);
    sweep();
    require(!wrt::external_valid(s, internal.ref_val) && drops == 1, "unowned external release");
    let again, new_err = wrt::create_owned_extern_ref(s, 9, 1007);
    require(wtype::err_is_ok(new_err) && again != current, "renew resource");
    wrt::close_externals(s) { ident, key =>
        require(ident == 9 && key == 1007, "teardown identity");
        drops += 1;
    };
    require(drops == 2, "teardown with outstanding roots");
}

fn parked(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var script = wconf::Script {};
    script.workers.push(wconf::Worker {});
    s.waiters.push(wrt::AtomicWaiter {});
    s.stack.push(wtype::val_ref(object(s, [wtype::val_i32(1)])));
    s.locals.push(wtype::val_ref(object(s, [wtype::val_i32(2)])));
    wrt::publish_value(s, wtype::val_i32(0));
    require(s.published.len == 0, "scalar results are not roots");
    wconf::park_worker(script, s, 0);
    collect(s, 2, 0);
    wconf::restore_worker(script, s);
    let _ = s.stack.pop();
    collect(s, 1, 1);
    wconf::park_worker(script, s, 0);
    script.workers[0].deadline = 0;
    require(wconf::select_worker(script, s) == -3, "cancel parked worker");
    collect(s, 0, 1);
}

// P079 compares the logical x64 field charge and number of arena slots.
// The growable Goose buffers do not expose the allocator's capacity.
fn snapshot(s: const wrt::Store&, label: const u8[:]) {
    let count = s.gc_order.len;
    let fields = s.gc_vals.len * wrt::GC_FIELD;
    let payload = wrt::gc_payload_bytes(s);
    require(payload == count*wrt::GC_HEADER + fields, "payload follows live fields");
    require(count+s.gc_free.len == s.gc_objs.len, "bounded metadata");
    print(label," ",count," ",payload," ",fields," ",s.gc_objs.len);
}

fn reuse(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    s.limits.max_store_objects = 1024;
    var fields: wtype::Value[>..] = [];
    fields.resize(16,wtype::val_i32(7));
    var roots: wrt::RootToken[>..] = [];
    snapshot(s,"gc_large_small before");
    for pass in 2 {
        let n: i64 = if pass == 0 { 1024 } else { 4 };
        if pass == 1 { fields.resize(1,wtype::Value {}); }
        for j in n {
            let r,e = wrt::gc_alloc_array(s,0,0,fields);
            require(wtype::err_is_ok(e),"allocate array");
            roots.push(root(s,r));
        }
        let bytes = s.gc_bytes;
        collect(s,n,0);
        require(bytes == s.gc_bytes && s.gc_objs.len == 1024, "retain charge and reuse slots");
        if pass == 0 { snapshot(s,"gc_large_small large"); }
        else { snapshot(s,"gc_large_small small"); }
        while roots.len > 0 {
            var token = roots.pop();
            release(s,token);
        }
        collect(s,0,n);
        if pass == 0 { snapshot(s,"gc_large_small cleared"); }
        else { snapshot(s,"gc_large_small final"); }
    }
}

fn failed_allocation(eng: const wrt::Engine&) {
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var fields: wtype::Value[>..] = [];
    fields.resize(4,wtype::val_i32(7));
    s.limits.max_store_objects = 1;
    let r,e = wrt::gc_alloc_array(s,0,0,fields);
    require(wtype::err_is_ok(e),"initial four fields");
    snapshot(s,"gc_failure before");
    let bytes = s.gc_bytes;
    for pass in 2 {
        if pass == 1 {
            s.limits.max_store_objects = 1024;
            s.limits.max_gc_bytes = bytes;
            fields.resize(512,wtype::val_i32(7));
        }
        let _,fail = wrt::gc_alloc_array(s,0,0,fields);
        require(fail.kind == wtype::ErrorKind.ResourceLimit && s.gc_bytes == bytes
            && s.gc_order.len == 1 && s.gc_objs.len == 1 && s.gc_free.len == 0
            && s.gc_vals.len == 4, "failure preserves arena");
        for v in s.gc_vals { require(v == wtype::val_i32(7),"failure preserves fields"); }
    }
    var token = root(s,r);
    collect(s,1,0);
    release(s,token);
    collect(s,0,1);
    snapshot(s,"gc_failure final");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    reuse(eng);
    failed_allocation(eng);
    cycles(eng);
    descriptors(eng);
    budgets(eng);
    repeated_references(eng);
    numeric_arrays(eng);
    guest_bytes(eng);
    deep_chain(eng);
    copies(eng);
    providers(eng);
    exceptions(eng);
    reentrant(eng);
    owned_external(eng);
    parked(eng);
    let argv = args();
    forced(eng, argv[1]);
}
