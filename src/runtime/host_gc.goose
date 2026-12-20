namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.packed;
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

fn gc_layout(eng: const Engine&, m: ModuleHandle, type_idx: u32) -> GcLayout, wtype::Error {
    if !module_handle_valid(eng,m) {
        return GcLayout {0,-1,0},wtype::err_new(wtype::ErrorKind.Host,"module belongs to another engine");
    }
    return gc_layout(eng,m.index,type_idx);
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

// Schedule minor collections by the logical size of host allocations.
// Interpreter Value storage still obeys the independent Store byte limit.
// A zero budget keeps explicit-only collection for existing embedders.
fn set_host_nursery(s: Store&, bytes: i64) -> wtype::Error {
    if bytes < 0 { return wtype::err_new(wtype::ErrorKind.Host,"negative nursery size"); }
    s.host_nursery_limit = bytes;
    return wtype::err_ok();
}

fn field_width(storage: wtype::StorageType) -> i64 {
    if storage.kind == wtype::StorageKind.I8 { return 1; }
    if storage.kind == wtype::StorageKind.I16 { return 2; }
    let kind = storage.val_type.kind;
    if kind == wtype::ValKind.V128 { return 16; }
    if kind == wtype::ValKind.I64 || kind == wtype::ValKind.F64 { return 8; }
    return 4;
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
    var size: i64 = 8;
    for value,i in fields {
        let field = eng.pool.fields[ty.start1+(if array { 0 } else { i })];
        size += field_width(field.storage);
        if !value_matches(eng,s,layout.mod_id,value,wtype::storage_unpacked(field.storage)) {
            return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"field type mismatch");
        }
    }
    size = (size+7)& -8;
    if s.host_nursery_limit > 0 && s.host_nursery_used > 0 && size > s.host_nursery_limit-s.host_nursery_used {
        // Preserve references passed directly as initializer values.
        let base = s.active_roots.len;
        for v in fields { if traceable(v) { s.active_roots.push(v); } }
        let _,collected = store_collect_minor(s);
        s.active_roots.resize(base,wtype::Value {});
        if !wtype::err_is_ok(collected) { return RootToken {},collected; }
    }
    let refval,err = gc_allocate(s,layout.mod_id,layout.type_idx,array,fields,false,wtype::RefVal {});
    if !wtype::err_is_ok(err) { return RootToken {},err; }
    if s.host_nursery_limit > 0 { s.host_nursery_used += size; }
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
    let value = array_read(s,obj,index);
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
    array_write(s,obj,index,v);
    return wtype::err_ok();
}

fn packed_type(eng: const Engine&, layout: GcLayout, kind: wtype::StorageKind) -> bool {
    if layout.engine != eng.engine_id { return false; }
    let _,err = gc_layout(eng,layout.mod_id,layout.type_idx);
    if !wtype::err_is_ok(err) { return false; }
    let ty = eng_subtype(eng,layout.mod_id,layout.type_idx);
    return ty.comp_kind == wtype::CompositeKind.Array && eng.pool.fields[ty.start1].storage.kind == kind;
}

fn scope_i8_fill(eng: const Engine&, s: Store&, scope: RootScope&, layout: GcLayout,
                 n: i64, fill: u8) -> RootToken, wtype::Error {
    if !packed_type(eng,layout,wtype::StorageKind.I8) || s.engine_id != layout.engine
        || (scope.owner != 0 && scope.owner != s.store_id) {
        return RootToken {},wtype::err_new(wtype::ErrorKind.Host,"expected local i8 array layout and scope");
    }
    if n < 0 || n > 0xffffffff || (n as u64) > s.limits.max_table_elements
        || n+GC_HEADER > s.limits.max_gc_bytes || s.root_serial == 0xffffffffffffffff {
        return RootToken {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"byte array limit");
    }
    let size = (n+15)& -8;
    // A large array goes directly to old space even when it would fit
    // in the nursery. Zero keeps explicit-only collection.
    let nursery = s.host_nursery_limit == 0 || (size < 32768 && size <= s.host_nursery_limit);
    if nursery && s.host_nursery_limit > 0 && size > s.host_nursery_limit-s.host_nursery_used {
        let _,collected = store_collect_minor(s);
        if !wtype::err_is_ok(collected) { return RootToken {},collected; }
    }
    let count = byte_page_count(n);
    // Keep ordinary old-space slots reusable regardless of their fill
    // byte. Larger zero arrays retain the sparse representation.
    let materialize = fill != 0 || (!nursery && n <= s.host_nursery_limit);
    // Reuse dead pages before expanding a full old arena. Retain the
    // initial allocation budget while the arena is still small.
    var pressure = false;
    if materialize && !nursery && s.byte_data.len != 0 && s.byte_free.len < count {
        // Grow the collection threshold geometrically when the live
        // working set grows. Only materialize pages on demand.
        var budget = s.host_nursery_limit;
        while budget < s.byte_data.len { budget *= 2; }
        pressure = (count-s.byte_free.len)*BYTE_PAGE > budget-s.byte_data.len;
    }
    if pressure || (s.host_nursery_limit > 0 && s.gc_bytes > s.limits.max_gc_bytes-GC_HEADER-n) {
        let _,collected = store_collect(s);
        if !wtype::err_is_ok(collected) { return RootToken {},collected; }
    }
    if s.gc_bytes > s.limits.max_gc_bytes-GC_HEADER-n || s.gc_order.len >= 0x3fffffff {
        return RootToken {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"guest heap byte budget exceeded");
    }
    let r,err = gc_alloc_array(s,layout.mod_id,layout.type_idx,[]);
    if !wtype::err_is_ok(err) { return RootToken {},err; }
    let handle = byte_register(s,r.idx,nursery);
    let at = s.byte_pages.len;
    s.gc_objs[r.idx].byte_handle = handle;
    s.gc_objs[r.idx].fields_start = at;
    s.gc_objs[r.idx].fields_len = n;
    s.gc_bytes += n;
    if nursery && s.host_nursery_limit > 0 { s.host_nursery_used += size; }
    s.byte_pages.resize(at+count,-1);
    if materialize {
        for j in count {
            let base = byte_page(s,at+j);
            if fill != 0 { fill_span(s.byte_data[base..base+BYTE_PAGE],fill); }
        }
    }
    let token,e = gc_root(s,r);
    if wtype::err_is_ok(e) {
        scope.owner = s.store_id;
        scope.tokens.push(token);
    }
    return token,e;
}

fn scope_i8_array(eng: const Engine&, s: Store&, scope: RootScope&, layout: GcLayout,
                  bytes: const u8[:], padded: bool = false) -> RootToken, wtype::Error {
    let n = if padded { (bytes.len+7)& -8 } else { bytes.len };
    let token,e = scope_i8_fill(eng,s,scope,layout,n,0);
    if !wtype::err_is_ok(e) { return token,e; }
    let obj,read = rooted_object(eng,s,token);
    if !wtype::err_is_ok(read) { return RootToken {},read; }
    for j in byte_page_count(bytes.len) {
        let start = j*BYTE_PAGE;
        let count = min(bytes.len-start,BYTE_PAGE);
        let pos = obj.fields_start+j;
        // Untouched pages read as zero without occupying backing storage.
        if s.byte_pages[pos] < 0 {
            var k: i64 = 0;
            while k < count && bytes[start+k] == 0 { k += 1; }
            if k == count { continue; }
        }
        let base = byte_page(s,pos);
        s.byte_data[base..base+count].move_from(bytes[start..start+count]);
    }
    return token,e;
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
    if obj.byte_handle == 0 {
        for i in dst.len { dst[i] = s.gc_vals[obj.fields_start+i].lo as! u8; }
        return wtype::err_ok();
    }
    for j in byte_page_count(dst.len) {
        let start = j*BYTE_PAGE;
        let base = s.byte_pages[obj.fields_start+j];
        let count = min(dst.len-start,BYTE_PAGE);
        if base < 0 { fill_span(dst[start..start+count],0); }
        else { dst[start..start+count].move_from(s.byte_data[base..base+count]); }
    }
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

// The raw Goose representation is a Store-qualified slot and generation.
// An unrooted copy is only usable until its object is collected.
fn root_ref(s: const Store&, token: RootToken) -> wtype::RefVal, wtype::Error {
    let v,e = rooted_value(s,token);
    if wtype::err_is_ok(e) && v.kind == wtype::ValKind.Ref {
        return v.ref_val,validate_reference(s,v.ref_val);
    }
    return wtype::RefVal {},wtype::err_new(wtype::ErrorKind.Host,"foreign or expired reference root");
}

fn weak_operand(s: const Store&, r: wtype::RefVal, optional: bool) -> bool {
    if optional && (r.kind == wtype::RefKind.Null || r.kind == wtype::RefKind.I31) { return true; }
    return (gc_ref(r) || r.kind == wtype::RefKind.Extern) && validate_reference(s,r).kind == wtype::ErrorKind.None;
}

fn insert_ephemeron(s: Store&, owner: wtype::RefVal, key: wtype::RefVal,
                    value: wtype::RefVal, weak: bool = false) -> WeakHandle, wtype::Error {
    if !weak_operand(s,owner,false) || !weak_operand(s,key,false) || !weak_operand(s,value,true)
        || (weak && value.kind != wtype::RefKind.Null) {
        return WeakHandle {},wtype::err_new(wtype::ErrorKind.Host,"invalid weak reference operands");
    }
    var slot = s.weak_entries.len as u32;
    if s.weak_free.len > 0 { slot = s.weak_free.pop(); }
    else {
        if s.weak_entries.len >= s.limits.max_gc_mark_work || s.weak_entries.len >= 0xffffffff {
            return WeakHandle {},wtype::err_new(wtype::ErrorKind.ResourceLimit,"weak reference limit");
        }
        s.weak_entries.push(WeakEntry {});
    }
    let gen = s.weak_entries[slot].generation;
    s.weak_entries[slot] = WeakEntry { gen,owner,key,value,weak,true };
    return WeakHandle { s.store_id,slot,gen },wtype::err_ok();
}

fn weak_ref(s: Store&, owner: wtype::RefVal, target: wtype::RefVal) -> WeakHandle, wtype::Error {
    return insert_ephemeron(s,owner,target,wtype::RefVal {},true);
}

fn weak_live(s: const Store&, handle: WeakHandle) -> bool, wtype::Error {
    if handle.store != s.store_id { return false,wtype::err_new(wtype::ErrorKind.Host,"foreign weak handle"); }
    return handle.slot < s.weak_entries.len && s.weak_entries[handle.slot].live
        && s.weak_entries[handle.slot].generation == handle.generation,wtype::err_ok();
}

fn remove_weak(s: Store&, handle: WeakHandle) -> wtype::Error {
    let live,err = weak_live(s,handle);
    if live { retire_weak(s,handle.slot); }
    return err;
}

fn upgrade_weak(s: Store&, scope: RootScope&, handle: WeakHandle) -> RootToken, bool, wtype::Error {
    let live,err = weak_live(s,handle);
    if !live { return RootToken {},false,err; }
    let entry = s.weak_entries[handle.slot];
    if !entry.weak || (scope.owner != 0 && scope.owner != s.store_id) {
        return RootToken {},false,wtype::err_new(wtype::ErrorKind.Host,"expected weak reference and local scope");
    }
    let token,e = root_value(s,wtype::val_ref(entry.key),gc_ref(entry.key));
    if !wtype::err_is_ok(e) { return RootToken {},false,e; }
    scope.owner = s.store_id;
    scope.tokens.push(token);
    return token,true,wtype::err_ok();
}

enum EphemeronUpdate { Retired, Mismatch, Updated }

fn ephemeron_value(s: const Store&, handle: WeakHandle) -> wtype::RefVal, bool, wtype::Error {
    let live,err = weak_live(s,handle);
    if !live { return wtype::RefVal {},false,err; }
    let entry = s.weak_entries[handle.slot];
    if entry.weak { return wtype::RefVal {},false,wtype::err_new(wtype::ErrorKind.Host,"expected ephemeron"); }
    return entry.value,true,wtype::err_ok();
}

fn ephemeron_matches(s: const Store&, handle: WeakHandle, owner: wtype::RefVal, key: wtype::RefVal) -> bool,wtype::Error {
    let live,err = weak_live(s,handle);
    if !live { return false,err; }
    let entry = s.weak_entries[handle.slot];
    return !entry.weak && entry.owner == owner && entry.key == key,wtype::err_ok();
}

fn update_ephemeron(s: Store&, handle: WeakHandle, owner: wtype::RefVal, key: wtype::RefVal,
                    value: wtype::RefVal) -> EphemeronUpdate,wtype::Error {
    let live,err = weak_live(s,handle);
    if !live { return EphemeronUpdate.Retired,err; }
    let same,e = ephemeron_matches(s,handle,owner,key);
    if !same { return EphemeronUpdate.Mismatch,e; }
    if !weak_operand(s,value,true) {
        return EphemeronUpdate.Mismatch,wtype::err_new(wtype::ErrorKind.Host,"invalid ephemeron value");
    }
    s.weak_entries[handle.slot].value = value;
    return EphemeronUpdate.Updated,wtype::err_ok();
}

fn register_weak_table(eng: const Engine&, s: Store&, token: RootToken) -> wtype::Error {
    let obj,err = rooted_object(eng,s,token);
    if !wtype::err_is_ok(err) { return err; }
    if !obj.is_array || obj.fields_len%2 != 0 {
        return wtype::err_new(wtype::ErrorKind.Host,"expected array of key/value pairs");
    }
    let ty = eng_subtype(eng,obj.mod_id,obj.type_idx);
    let field = eng.pool.fields[ty.start1];
    let elem = wtype::storage_unpacked(field.storage);
    if !field.mutable || elem.kind != wtype::ValKind.Ref || !elem.ref_type.nullable
        || (elem.ref_type.heap.kind != wtype::HeapKind.Eq && elem.ref_type.heap.kind != wtype::HeapKind.Any) {
        return wtype::err_new(wtype::ErrorKind.Host,"expected mutable eqref or anyref array");
    }
    let r,e = root_ref(s,token);
    if wtype::err_is_ok(e) { s.gc_objs[r.idx].weak_table = true; }
    return e;
}
