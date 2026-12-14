namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;
import runtime.gc;

// Layouts name validated module types in an Engine. Object handles are
// Store-local root registrations. Each scope owns its registrations,
// including when an outer and inner scope have interleaved allocations.
struct GcLayout {
    engine: u64,
    mod_id: i64,
    type_idx: u32,
}

root struct RootScope {
    owner: u64 = 0,
    tokens: RootToken[>..] = [],
}

fn gc_layout(eng: const Engine&, mod_id: i64, type_idx: u32) -> GcLayout, wtype::Error {
    let layout = GcLayout { eng.engine_id,mod_id,type_idx };
    if mod_id < 0 || mod_id >= eng.modules.len || type_idx >= eng.modules[mod_id].subtypes_len {
        return layout,wtype::err_new(wtype::ErrorKind.Host,"invalid GC type index");
    }
    let ty = eng_subtype(eng,mod_id,type_idx);
    if ty.has_descriptor || (ty.comp_kind != wtype::CompositeKind.Struct && ty.comp_kind != wtype::CompositeKind.Array) {
        return layout,wtype::err_new(wtype::ErrorKind.Host,"expected ordinary struct or array layout");
    }
    return layout,wtype::err_ok();
}

fn close_roots(s: Store&, scope: RootScope&) -> wtype::Error {
    if scope.owner != 0 && scope.owner != s.store_id {
        return wtype::err_new(wtype::ErrorKind.Host,"foreign root scope");
    }
    while scope.tokens.len > 0 {
        var token = scope.tokens.pop();
        let err = release_root(s,token);
        if !wtype::err_is_ok(err) { return err; }
    }
    scope.owner = 0;
    return wtype::err_ok();
}

fn scope_object(eng: const Engine&, s: Store&, scope: RootScope&, layout: GcLayout,
                fields: const wtype::Value[:]) -> RootToken, wtype::Error {
    if layout.engine != eng.engine_id || s.engine_id != layout.engine || (scope.owner != 0 && scope.owner != s.store_id) {
        return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"foreign layout or root scope");
    }
    let _,valid = gc_layout(eng,layout.mod_id,layout.type_idx);
    if !wtype::err_is_ok(valid) { return RootToken {},valid; }
    let ty = eng_subtype(eng,layout.mod_id,layout.type_idx);
    let array = ty.comp_kind == wtype::CompositeKind.Array;
    if !array && ty.len1 != fields.len {
        return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"struct field count");
    }
    if s.root_serial == 0xffffffffffffffff {
        return RootToken {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"root identity exhaustion");
    }
    for value,i in fields {
        let field = eng.pool.fields[ty.start1+(if array { 0 } else { i })];
        if !value_matches(eng,s,layout.mod_id,value,wtype::storage_unpacked(field.storage)) {
            return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"field type mismatch");
        }
    }
    let refval,err = gc_allocate(s,layout.mod_id,layout.type_idx,array,fields,false,wtype::RefVal {});
    if !wtype::err_is_ok(err) { return RootToken {},err; }
    let token,e = gc_root(s,refval);
    if wtype::err_is_ok(e) {
        scope.owner = s.store_id;
        scope.tokens.push(token);
    }
    return token,e;
}

fn rooted_object(eng: const Engine&, s: const Store&, token: RootToken) -> GcObjRec, wtype::Error {
    if token.store == s.store_id && s.engine_id == eng.engine_id {
        for entry in s.roots {
            if entry.id == token.id && entry.object_only {
                let r = entry.value.ref_val;
                let err = gc_check(s,r);
                if !wtype::err_is_ok(err) { return GcObjRec {},err; }
                let obj = s.gc_objs[r.idx];
                let _,valid = gc_layout(eng,obj.mod_id,obj.type_idx);
                return obj,valid;
            }
        }
    }
    return GcObjRec {},wtype::err_new(wtype::ErrorKind.Host,"foreign or expired object root");
}

fn host_field(eng: const Engine&, s: const Store&, token: RootToken, index: i64) -> wtype::Value, wtype::Error {
    let obj,err = rooted_object(eng,s,token);
    if !wtype::err_is_ok(err) { return wtype::Value {},err; }
    if index < 0 || index >= obj.fields_len {
        return wtype::Value {},wtype::err_new(wtype::ErrorKind.Host,"field index out of bounds");
    }
    let ty = eng_subtype(eng,obj.mod_id,obj.type_idx);
    let field = eng.pool.fields[ty.start1+(if obj.is_array { 0 } else { index })];
    let value = s.gc_vals[obj.fields_start+index];
    if field.storage.kind == wtype::StorageKind.I8 { return wtype::val_u32(value.lo as! u8),wtype::err_ok(); }
    if field.storage.kind == wtype::StorageKind.I16 { return wtype::val_u32(value.lo as! u16),wtype::err_ok(); }
    return value,wtype::err_ok();
}

fn host_set_field(eng: const Engine&, s: Store&, token: RootToken, index: i64, v: wtype::Value) -> wtype::Error {
    let obj,err = rooted_object(eng,s,token);
    if !wtype::err_is_ok(err) { return err; }
    if index < 0 || index >= obj.fields_len { return wtype::err_new(wtype::ErrorKind.Host,"field index out of bounds"); }
    let ty = eng_subtype(eng,obj.mod_id,obj.type_idx);
    let field = eng.pool.fields[ty.start1+(if obj.is_array { 0 } else { index })];
    if !field.mutable || !value_matches(eng,s,obj.mod_id,v,wtype::storage_unpacked(field.storage)) {
        return wtype::err_new(wtype::ErrorKind.Host,"field not writable or type mismatch");
    }
    s.gc_vals[obj.fields_start+index] = v;
    return wtype::err_ok();
}

fn packed_type(eng: const Engine&, layout: GcLayout, kind: wtype::StorageKind) -> bool {
    if layout.engine != eng.engine_id { return false; }
    let _,err = gc_layout(eng,layout.mod_id,layout.type_idx);
    if !wtype::err_is_ok(err) { return false; }
    let ty = eng_subtype(eng,layout.mod_id,layout.type_idx);
    return ty.comp_kind == wtype::CompositeKind.Array && eng.pool.fields[ty.start1].storage.kind == kind;
}

fn scope_i8_array(eng: const Engine&, s: Store&, scope: RootScope&, layout: GcLayout,
                  bytes: const u8[:], padded: bool = false) -> RootToken, wtype::Error {
    if !packed_type(eng,layout,wtype::StorageKind.I8) {
        return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"expected i8 array");
    }
    let n = if padded { (bytes.len+7)& -8 } else { bytes.len };
    let err = gc_check_payload(s,n,true);
    if !wtype::err_is_ok(err) { return RootToken {},err; }
    var values: wtype::Value[>..] = [];
    for b in bytes { values.push(wtype::val_u32(b)); }
    values.resize(n,wtype::val_u32(0));
    return scope_object(eng,s,scope,layout,values);
}

fn scope_i16_array(eng: const Engine&, s: Store&, scope: RootScope&, layout: GcLayout,
                   units: const u16[:]) -> RootToken, wtype::Error {
    if !packed_type(eng,layout,wtype::StorageKind.I16) {
        return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"expected i16 array");
    }
    let err = gc_check_payload(s,units.len,true);
    if !wtype::err_is_ok(err) { return RootToken {},err; }
    var values: wtype::Value[>..] = [];
    for unit in units { values.push(wtype::val_u32(unit)); }
    return scope_object(eng,s,scope,layout,values);
}

fn packed_object(eng: const Engine&, s: const Store&, token: RootToken, kind: wtype::StorageKind) -> GcObjRec, wtype::Error {
    let obj,err = rooted_object(eng,s,token);
    if !wtype::err_is_ok(err) { return obj,err; }
    if !packed_type(eng,GcLayout { eng.engine_id,obj.mod_id,obj.type_idx },kind) {
        return obj,wtype::err_new(wtype::ErrorKind.Host,"wrong packed array storage");
    }
    return obj,wtype::err_ok();
}

fn copy_to_i8_slice(eng: const Engine&, s: const Store&, token: RootToken, dst: u8[:]) -> wtype::Error {
    let obj,err = packed_object(eng,s,token,wtype::StorageKind.I8);
    if !wtype::err_is_ok(err) { return err; }
    if obj.fields_len != dst.len { return wtype::err_trap(wtype::TrapCode.Other,"out of bounds array access"); }
    for i in dst.len { dst[i] = s.gc_vals[obj.fields_start+i].lo as! u8; }
    return wtype::err_ok();
}

fn copy_to_i16_slice(eng: const Engine&, s: const Store&, token: RootToken, dst: u16[:]) -> wtype::Error {
    let obj,err = packed_object(eng,s,token,wtype::StorageKind.I16);
    if !wtype::err_is_ok(err) { return err; }
    if obj.fields_len != dst.len { return wtype::err_trap(wtype::TrapCode.Other,"out of bounds array access"); }
    for i in dst.len { dst[i] = s.gc_vals[obj.fields_start+i].lo as! u16; }
    return wtype::err_ok();
}

// Interpreter fields occupy Value slots. Materialize a temporary view
// for the duration of the callback, preserving unpaired surrogate units.
fn with_i16_slice<Read>(eng: const Engine&, s: const Store&, token: RootToken) -> bool, wtype::Error {
    let obj,err = packed_object(eng,s,token,wtype::StorageKind.I16);
    if !wtype::err_is_ok(err) { return false,err; }
    var units: u16[>..] = [];
    for i in obj.fields_len { units.push(s.gc_vals[obj.fields_start+i].lo as! u16); }
    let view: const u16[:] = units;
    return Read(view),wtype::err_ok();
}
