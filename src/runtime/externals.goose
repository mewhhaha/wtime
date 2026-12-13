namespace wrt;

import std;
import types.types;
import types.error;
import runtime.store;

fn external_valid(s: const Store&, r: wtype::RefVal) -> bool {
    r.kind == wtype::RefKind.Extern && r.owner == s.store_id && r.idx < s.externs.len
        && s.externs[r.idx].alive && r.gen == s.externs[r.idx].generation
}

fn extern_identity(s: const Store&, v: wtype::Value) -> u32, bool, wtype::Error {
    if v.kind != wtype::ValKind.Ref || v.ref_val.kind != wtype::RefKind.Extern { return 0, false, wtype::err_ok(); }
    if !external_valid(s, v.ref_val) { return 0, false, wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    return s.externs[v.ref_val.idx].identity, true, wtype::err_ok();
}

fn intern_external(s: Store&, identity: u32, owned: bool, resource: u64) -> wtype::Value, wtype::Error {
    var idx = s.externs.len as u32;
    for i in s.externs.len {
        let obj = s.externs[i];
        if obj.alive && obj.identity == identity {
            if owned && obj.owned {
                return wtype::Value {}, wtype::err_new(wtype::ErrorKind.Host, "external identity already owns a resource");
            }
            idx = i as u32;
            break;
        }
    }
    if idx == s.externs.len {
        let budget = reserve_objects(s, 1);
        if !wtype::err_is_ok(budget) { return wtype::Value {}, budget; }
        if s.extern_free.len > 0 { idx = s.extern_free.pop(); }
        else { s.externs.push(ExternalObject {}); }
        let gen = s.externs[idx].generation;
        s.externs[idx] = ExternalObject { identity: identity, generation: gen, .. };
        s.extern_live += 1;
    }
    if owned {
        s.externs[idx].owned = true;
        s.externs[idx].resource = resource;
    }
    var r = wtype::ref_extern(idx);
    r.owner = s.store_id;
    r.gen = s.externs[idx].generation;
    let v = wtype::val_ref(r);
    s.published.push(v);
    return v, wtype::err_ok();
}

fn create_extern_ref(s: Store&, identity: u32) -> wtype::Value, wtype::Error {
    return intern_external(s, identity, false, 0);
}

fn create_owned_extern_ref(s: Store&, identity: u32, resource: u64) -> wtype::Value, wtype::Error {
    return intern_external(s, identity, true, resource);
}

fn retire_external(s: Store&, idx: i64) {
    let obj = s.externs[idx];
    if obj.owned { s.released_externs.push(ReleasedExternal { identity: obj.identity, resource: obj.resource }); }
    s.externs[idx].alive = false;
    s.extern_live -= 1;
    if obj.generation != 0xffffffffffffffff {
        s.externs[idx].generation += 1;
        s.extern_free.push(idx as u32);
    }
}

// Drain only after a successful sweep. Resources still owned at Store
// teardown can be released with the same host callback.
fn drain_external_releases<Release>(s: Store&) {
    while s.released_externs.len > 0 {
        let released = s.released_externs.pop();
        Release(released.identity, released.resource);
    }
}

fn close_externals<Release>(s: Store&) {
    for i in s.externs.len {
        if s.externs[i].alive { retire_external(s, i); }
    }
    drain_external_releases(s) { id, resource => Release(id, resource) };
}
