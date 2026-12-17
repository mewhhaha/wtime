import std;
import os;
import dictionary;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.error;
import component.resource;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print("resource table: ", label); exit(1); }
}

fn success(err: const wcomp::ComponentError&) {
    if err.kind != wcomp::ComponentErrorKind.None { print(err.message); exit(1); }
}

// Ported from wtime-component/src/resource.rs.
fn transfers() {
    var table = wcomp::ResourceTable { max_handles: 1, .. };
    let ty = wcomp::fresh_resource_type_id();
    wcomp::register_type(table, ty, "fd", false);
    let first, created = wcomp::new_host_own(table, ty, 5, 42);
    success(created);
    let _, overflow = wcomp::new_own(table, ty, 99);
    check(overflow.kind == wcomp::ComponentErrorKind.LimitExceeded, "capacity");
    let second, moved = wcomp::transfer_own(table, ty, first.table_id);
    success(moved);
    check(first.rep == second.rep && first.table_id != second.table_id && table.handles.count == 1, "transfer at capacity");
    let _, stale = wcomp::rep(table, ty, first.table_id);
    check(stale.kind == wcomp::ComponentErrorKind.Resource, "old ID invalidated");
    let key, found = wcomp::get_payload(table, ty, second.table_id, 5);
    success(found);
    check(key == 42, "payload follows handle");
    let third, again = wcomp::transfer_own(table, ty, second.table_id);
    success(again);
    check(!wcomp::rollback_transfer_own(table, ty, first.table_id, second.table_id), "stale rollback");
    check(wcomp::rollback_transfer_own(table, ty, second.table_id, third.table_id), "first rollback");
    check(wcomp::rollback_transfer_own(table, ty, first.table_id, second.table_id), "second rollback");
    let pending, dropped = wcomp::drop_handle(table, ty, first.table_id);
    success(dropped);
    check(table.handles.count == 0 && pending.callback.kind == wcomp::DestructorKind.Payload && pending.payload.key == 42, "release after rollback");
}

fn borrows() {
    var src = wcomp::ResourceTable {};
    let ty = wcomp::fresh_resource_type_id();
    let other = wcomp::fresh_resource_type_id();
    wcomp::register_type(src, ty, "counter", true);
    let _, init = wcomp::new_own(src, ty, 9);
    success(init);
    var t = wcomp::ResourceTable {};
    wcomp::clone_types_only(src, t, 3);
    check(t.handles.count == 0 && wcomp::locally_defined(t, ty) && wcomp::resource_type_name(t, ty) == "counter", "type clone");
    let h, created = wcomp::new_host_own(t, ty, 1, 1234);
    success(created);
    let _, bad_type = wcomp::rep(t, other, h.table_id);
    check(bad_type.kind == wcomp::ComponentErrorKind.Resource, "nominal identity");
    let err = wcomp::with_borrow_scope(t) { scope =>
        let a, first = wcomp::scoped_borrow(scope, t, ty, h.table_id, true);
        success(first);
        let b, second = wcomp::scoped_borrow(scope, t, ty, a.table_id, true);
        success(second);
        let _, limit = wcomp::create_borrow(t, ty, a.table_id);
        check(limit.kind == wcomp::ComponentErrorKind.LimitExceeded, "borrow capacity");
        let direct, lent = wcomp::scoped_borrow(scope, t, ty, b.table_id, false);
        success(lent);
        check(direct.table_id == h.table_id && !direct.owned && !b.owned, "lend resolves owner");
        let key, found = wcomp::get_payload(t, ty, b.table_id, 1);
        success(found);
        check(key == 1234, "borrow follows owner");
        let _, wrong = wcomp::get_payload(t, ty, b.table_id, 2);
        check(wrong.kind == wcomp::ComponentErrorKind.Resource, "payload type mismatch");
        let count, counted = wcomp::num_lends(t, h.table_id);
        success(counted);
        check(count == 3, "no leak on failed borrow");
        let _, blocked = wcomp::drop_handle(t, ty, h.table_id);
        check(blocked.kind == wcomp::ComponentErrorKind.Resource, "lent drop traps");
        let _, blocked_move = wcomp::transfer_own(t, ty, h.table_id);
        let _, invalid_move = wcomp::transfer_own(t, ty, a.table_id);
        check(blocked_move.kind == wcomp::ComponentErrorKind.Resource && invalid_move.kind == wcomp::ComponentErrorKind.Resource, "invalid ownership transfers");
        let _, early = wcomp::drop_handle(t, ty, a.table_id);
        success(early);
        wcomp::resource_error("call failed")
    };
    check(err.message == "call failed" && t.handles.count == 1, "error scope cleanup");
    let count, counted = wcomp::num_lends(t, h.table_id);
    success(counted);
    check(count == 0, "last borrow released");
    let _, released = wcomp::drop_handle(t, ty, h.table_id);
    success(released);
    check(t.handles.count == 0, "owner released");
}

fn destructors(eng: wrt::Engine&, store: wrt::Store&, t: wcomp::ResourceTable&) {
    let child = wcomp::fresh_resource_type_id();
    let parent = wcomp::fresh_resource_type_id();
    wcomp::register_type(t, child, "child", false, wcomp::ResourceDestructor { kind: wcomp::DestructorKind.Host, id: 1, .. });
    wcomp::register_type(t, parent, "parent", false, wcomp::ResourceDestructor { kind: wcomp::DestructorKind.Host, id: 2, .. });
    let sibling, first = wcomp::new_host_own(t, child, 1, 111);
    success(first);
    let p, second = wcomp::new_host_own(t, parent, 1, 222);
    success(second);
    var d, removed = wcomp::drop_handle(t, parent, p.table_id);
    success(removed);
    var calls: i64 = 0;
    let err = wcomp::invoke_dtor(eng, store, d) { op =>
        check(op.callback.id == 2 && op.payload.key == 222 && t.handles.count == 1, "parent dtor");
        let _, replaced = wcomp::new_host_own(t, child, 1, 999);
        success(replaced);
        var nested, dropped = wcomp::drop_handle(t, child, sibling.table_id);
        success(dropped);
        calls += 1;
        wcomp::invoke_dtor(eng, store, nested) { inner =>
            check(inner.callback.id == 1 && inner.payload.key == 111 && t.handles.count == 1, "reentrant child dtor");
            calls += 1;
            wcomp::ComponentError {}
        }
    };
    success(err);
    check(calls == 2 && d.callback.kind == wcomp::DestructorKind.None, "destructors consumed once");
}

fn guest_destructor(eng: wrt::Engine&, s: wrt::Store&, t: wcomp::ResourceTable&, wasm: const u8[:]) {
    let module_id, ec = wrt::engine_compile_module(eng, wasm);
    check(wtype::err_is_ok(ec), "compile guest dtor");
    let inst, ei = wrt::instantiate_module(eng, s, module_id);
    check(wtype::err_is_ok(ei), "instantiate guest dtor");
    let dtor, has_dtor = wrt::store_instance_export(s, inst, "destroy");
    let get, has_get = wrt::store_instance_export(s, inst, "last");
    check(has_dtor && has_get, "guest dtor exports");
    let ty = wcomp::fresh_resource_type_id();
    wcomp::register_type(t, ty, "guest", true, wcomp::ResourceDestructor { kind: wcomp::DestructorKind.Guest, id: dtor.addr, store_id: s.store_id });
    let handle, created = wcomp::new_own(t, ty, 0xabcdef01);
    success(created);
    var pending, dropped = wcomp::drop_handle(t, ty, handle);
    success(dropped);
    let invoked = wcomp::invoke_dtor(eng, s, pending) { op => wcomp::resource_error("unexpected host call") };
    success(invoked);
    var args: wtype::Value[>..] = [];
    let result = wrt::invoke_func(eng, s, get.addr, args);
    check(result.kind == wrt::OutcomeKind.Returned && result.results_len == 1
        && (s.last_results[result.results_start].lo as! u32) == 0xabcdef01, "guest received full rep");
}

fn main() {
    transfers();
    borrows();
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var store = wrt::Store {};
    wrt::store_init(store, eng);
    var table = wcomp::ResourceTable { max_handles: 2, .. };
    destructors(eng, store, table);
    let argv = args();
    var bytes: u8[>..] = [];
    if argv.len < 2 || !read_file(argv[1], bytes) { exit(2); }
    guest_destructor(eng, store, table, bytes);
}
