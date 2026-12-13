namespace wcomp;

import std;
import dictionary;
import component.error;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;

// The bootstrap runs on one host thread. Resource type IDs are nominal and
// independent of both a component's type indices and its table handles.
var next_resource_type_id: u32 = 1;

fn fresh_resource_type_id() -> u32 {
    let id = next_resource_type_id;
    next_resource_type_id = ((id as u64)+1) as! u32;
    return id;
}

struct ResourceHandle {
    type_id: u32 = 0,
    rep: u32 = 0,
    table_id: u32 = 0,
    owned: bool = false,
}

enum DestructorKind { None, Host, Guest, Payload }

struct ResourceDestructor {
    store_id: u64 = 0,
    kind: DestructorKind = DestructorKind.None,
    id: u32 = 0,
}

// The host owns the payload arena. Type and key identify the payload
// independently of the table ID, which changes on ownership transfers.
struct HostPayload {
    present: bool = false,
    kind: u32 = 0,
    key: u64 = 0,
}

struct PendingDtor {
    callback: ResourceDestructor = ResourceDestructor {},
    rep: u32 = 0,
    payload: HostPayload = HostPayload {},
}

struct ResourceMeta {
    local: bool = false,
    name_start: i64 = 0,
    name_len: i64 = 0,
    destructor: ResourceDestructor = ResourceDestructor {},
}

struct HandleEntry {
    handle: ResourceHandle = ResourceHandle {},
    lends: u32 = 0,
    owner: u32 = 0,
    payload: HostPayload = HostPayload {},
}

root struct ResourceTable {
    types: dictionary<u32, ResourceMeta> = dictionary<u32, ResourceMeta> {},
    handles: dictionary<u32, HandleEntry> = dictionary<u32, HandleEntry> {},
    names: u8[>..] = [],
    max_handles: i64 = 65536,
    next_handle: u32 = 1,
}

fn register_type(t: ResourceTable&, id: u32, name: const u8[:], local: bool, destructor: ResourceDestructor = ResourceDestructor {}) {
    let meta = ResourceMeta { local: local, name_start: t.names.len, name_len: name.len, destructor: destructor };
    t.names.append(name);
    let _ = t.types.insert(id, meta);
}

fn resource_type_name(t: ResourceTable&, id: u32) -> const u8[:] {
    let meta = t.types.get(id);
    if meta { return t.names[meta.name_start..meta.name_start+meta.name_len]; }
    return "";
}

fn locally_defined(t: ResourceTable&, id: u32) -> bool {
    let meta = t.types.get(id);
    if meta { return meta.local; }
    return false;
}

fn clone_types_only(src: ResourceTable&, dst: ResourceTable&, max_handles: i64) {
    dst.max_handles = max_handles;
    dst.next_handle = 1;
    dst.handles.clear();
    dst.types.clear();
    dst.names.clear();
    dst.names.append(src.names);
    src.types.each() { id, meta => let _ = dst.types.insert(id, meta); };
}

fn resource_error(msg: const u8[:]) -> ComponentError {
    return component_error(ComponentErrorKind.Resource, msg);
}

fn get_checked(t: ResourceTable&, type_id: u32, handle: u32) -> HandleEntry, ComponentError {
    var msg: u8[>..] = [];
    let entry = t.handles.get(handle);
    if entry {
        if entry.handle.type_id == type_id { return entry, ComponentError {}; }
        format(msg, "resource handle ", handle, " has type ResourceTypeId(", entry.handle.type_id, "), expected ResourceTypeId(", type_id, ")");
    } else { format(msg, "invalid or dropped resource handle ", handle); }
    return HandleEntry {}, resource_error(msg);
}

fn rep(t: ResourceTable&, type_id: u32, handle: u32) -> u32, ComponentError {
    let entry, err = get_checked(t, type_id, handle);
    return entry.handle.rep, err;
}

fn num_lends(t: ResourceTable&, handle: u32) -> u32, ComponentError {
    let entry = t.handles.get(handle);
    if entry { return entry.lends, ComponentError {}; }
    var msg: u8[>..] = [];
    format(msg, "unknown resource handle ", handle);
    return 0, resource_error(msg);
}

fn owner_entry(t: ResourceTable&, type_id: u32, handle: u32) -> HandleEntry, ComponentError {
    let e, err = get_checked(t, type_id, handle);
    if err.kind != ComponentErrorKind.None || e.handle.owned { return e, err; }
    return get_checked(t, type_id, e.owner);
}

fn get_payload(t: ResourceTable&, type_id: u32, handle: u32, kind: u32) -> u64, ComponentError {
    let entry, err = owner_entry(t, type_id, handle);
    if err.kind != ComponentErrorKind.None { return 0, err; }
    var msg: u8[>..] = [];
    if !entry.payload.present { format(msg, "resource handle ", handle, " has no host payload"); }
    else if entry.payload.kind != kind { format(msg, "resource handle ", handle, " host payload type mismatch"); }
    else { return entry.payload.key, ComponentError {}; }
    return 0, resource_error(msg);
}

fn alloc_handle(t: ResourceTable&, replacing: bool = false) -> u32, ComponentError {
    if t.handles.count >= t.max_handles && !replacing {
        var msg: u8[>..] = [];
        format(msg, "resource handle table limit ", t.max_handles, " exceeded");
        return 0, component_error(ComponentErrorKind.LimitExceeded, msg);
    }
    let start = t.next_handle;
    loop {
        let candidate = t.next_handle;
        t.next_handle = if candidate == 4294967295 { 1 } else { candidate+1 };
        if !t.handles.contains(candidate) { return candidate, ComponentError {}; }
        if t.next_handle == start { return 0, component_error(ComponentErrorKind.LimitExceeded, "exhausted resource handle IDs"); }
    }
}

fn allocate_owned(t: ResourceTable&, type_id: u32, value: u32, payload: HostPayload) -> ResourceHandle, ComponentError {
    let id, err = alloc_handle(t);
    if err.kind != ComponentErrorKind.None { return ResourceHandle {}, err; }
    let h = ResourceHandle { type_id: type_id, rep: if payload.present { id } else { value }, table_id: id, owned: true };
    let _ = t.handles.insert(id, HandleEntry { handle: h, payload: payload, .. });
    return h, ComponentError {};
}

fn new_own(t: ResourceTable&, type_id: u32, value: u32) -> u32, ComponentError {
    let h, err = allocate_owned(t, type_id, value, HostPayload {});
    return h.table_id, err;
}

fn new_host_own(t: ResourceTable&, type_id: u32, kind: u32, key: u64) -> ResourceHandle, ComponentError {
    return allocate_owned(t, type_id, 0, HostPayload { present: true, kind: kind, key: key });
}

fn transfer_own(t: ResourceTable&, type_id: u32, handle: u32) -> ResourceHandle, ComponentError {
    let entry, err = get_checked(t, type_id, handle);
    if err.kind != ComponentErrorKind.None { return ResourceHandle {}, err; }
    if !entry.handle.owned || entry.lends != 0 {
        var msg: u8[>..] = [];
        if !entry.handle.owned { format(msg, "cannot transfer ownership of borrowed resource handle ", handle); }
        else { format(msg, "cannot transfer resource handle ", handle, " while it has ", entry.lends, " active borrow(s)"); }
        return ResourceHandle {}, resource_error(msg);
    }
    // Allocate before removing the old entry to exclude its ID, even on wrap.
    let id, failure = alloc_handle(t, true);
    if failure.kind != ComponentErrorKind.None { return ResourceHandle {}, failure; }
    var next = entry;
    next.handle.table_id = id;
    let _ = t.handles.remove(handle);
    let _ = t.handles.insert(id, next);
    return next.handle, ComponentError {};
}

fn rollback_transfer_own(t: ResourceTable&, type_id: u32, old_id: u32, new_id: u32) -> bool {
    if old_id == 0 || t.handles.contains(old_id) { return false; }
    let entry, err = get_checked(t, type_id, new_id);
    if err.kind != ComponentErrorKind.None || !entry.handle.owned || entry.lends != 0 { return false; }
    var restored = entry;
    restored.handle.table_id = old_id;
    let _ = t.handles.remove(new_id);
    let _ = t.handles.insert(old_id, restored);
    return true;
}

fn borrow_resource(t: ResourceTable&, type_id: u32, handle: u32, resident: bool) -> ResourceHandle, ComponentError {
    let owner, err = owner_entry(t, type_id, handle);
    if err.kind != ComponentErrorKind.None { return ResourceHandle {}, err; }
    if owner.lends == 4294967295 { return ResourceHandle {}, resource_error("resource borrow counter overflow"); }
    let owner_id = owner.handle.table_id;
    var borrowed = owner.handle;
    borrowed.owned = false;
    if resident {
        let id, failure = alloc_handle(t);
        if failure.kind != ComponentErrorKind.None { return ResourceHandle {}, failure; }
        borrowed.table_id = id;
        let _ = t.handles.insert(id, HandleEntry { handle: borrowed, owner: owner_id, .. });
    }
    var updated = owner;
    updated.lends += 1;
    let _ = t.handles.insert(owner_id, updated);
    return borrowed, ComponentError {};
}

fn create_borrow(t: ResourceTable&, type_id: u32, handle: u32) -> ResourceHandle, ComponentError {
    return borrow_resource(t, type_id, handle, true);
}

fn lend(t: ResourceTable&, type_id: u32, handle: u32) -> ResourceHandle, ComponentError {
    return borrow_resource(t, type_id, handle, false);
}

fn end_lend(t: ResourceTable&, owner: u32) {
    let entry = t.handles.get(owner);
    if entry {
        if entry.lends > 0 { entry.lends -= 1; }
    }
}

fn drop_handle(t: ResourceTable&, type_id: u32, handle: u32) -> PendingDtor, ComponentError {
    let entry, err = get_checked(t, type_id, handle);
    if err.kind != ComponentErrorKind.None { return PendingDtor {}, err; }
    if entry.lends > 0 {
        var msg: u8[>..] = [];
        format(msg, "cannot drop resource handle ", handle, ": still lent to ", entry.lends, " active borrow(s)");
        return PendingDtor {}, resource_error(msg);
    }
    let _ = t.handles.remove(handle);
    if !entry.handle.owned { end_lend(t, entry.owner); return PendingDtor {}, ComponentError {}; }
    // A destructor can allocate or drop another handle. Return its arguments
    // only after the entry has been removed and the table borrow has ended.
    var pending = PendingDtor { rep: entry.handle.rep, payload: entry.payload, .. };
    let meta = t.types.get(type_id);
    if meta { pending.callback = meta.destructor; }
    if pending.callback.kind == DestructorKind.None && entry.payload.present { pending.callback.kind = DestructorKind.Payload; }
    return pending, ComponentError {};
}

root struct CallBorrowScope {
    direct: u32[>..] = [],
    borrows: ResourceHandle[>..] = [],
}

fn scoped_borrow(scope: CallBorrowScope&, t: ResourceTable&, type_id: u32, handle: u32, resident: bool) -> ResourceHandle, ComponentError {
    let borrowed, err = borrow_resource(t, type_id, handle, resident);
    if err.kind == ComponentErrorKind.None {
        if resident { scope.borrows.push(borrowed); }
        else { scope.direct.push(borrowed.table_id); }
    }
    return borrowed, err;
}

fn release_all(scope: CallBorrowScope&, t: ResourceTable&) {
    for i in scope.borrows.len {
        let h = scope.borrows[scope.borrows.len-1-i];
        if t.handles.contains(h.table_id) { let _, _ = drop_handle(t, h.type_id, h.table_id); }
    }
    for i in scope.direct.len { end_lend(t, scope.direct[scope.direct.len-1-i]); }
    scope.borrows.clear();
    scope.direct.clear();
}

fn with_borrow_scope<F>(t: ResourceTable&) -> ComponentError {
    var scope = CallBorrowScope {};
    let result = F(&scope);
    release_all(scope, t);
    return result;
}

// Host payloads and callbacks are dispatched by the embedding. The
// operation is consumed before any reentrant code can observe it.
fn invoke_dtor<F>(eng: wrt::Engine&, s: wrt::Store&, pending: PendingDtor&) -> ComponentError {
    let dtor = pending;
    pending = PendingDtor {};
    let cb = dtor.callback;
    if cb.kind == DestructorKind.None { return ComponentError {}; }
    if cb.kind != DestructorKind.Guest { return F(dtor); }
    if cb.store_id != s.store_id { return resource_error("resource destructor belongs to another Store"); }
    let args: wtype::Value[1] = [wtype::val_i32(dtor.rep as! i32)];
    let result = wrt::invoke_func(eng, s, cb.id, args);
    if result.kind == wrt::OutcomeKind.Error { return runtime_error(result.err); }
    if result.kind == wrt::OutcomeKind.Returned { return ComponentError {}; }
    if result.kind == wrt::OutcomeKind.Exception { return resource_error("resource destructor threw uncaught exception"); }
    return resource_error("resource destructor suspended");
}
