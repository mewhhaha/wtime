namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.packed;
import runtime.externals;

// Logical x64 accounting measured with Rust Store::gc_payload_bytes.
let GC_HEADER: i64 = 80;
let GC_FIELD: i64 = 32;

struct CollectionStats {
    live: i64 = 0,
    reclaimed: i64 = 0,
}

fn field_width(storage: wtype::StorageType) -> i64 {
    if storage.kind == wtype::StorageKind.I8 { return 1; }
    if storage.kind == wtype::StorageKind.I16 { return 2; }
    let kind = storage.val_type.kind;
    if kind == wtype::ValKind.V128 { return 16; }
    if kind == wtype::ValKind.I64 || kind == wtype::ValKind.F64 { return 8; }
    return 4;
}

fn gc_payload_bytes(s: const Store&) -> i64 { s.gc_bytes }

fn gc_check_payload(s: const Store&, count: i64, array: bool) -> wtype::Error {
    if array && (count as u64) > s.limits.max_table_elements {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "array length budget");
    }
    let available = s.limits.max_gc_bytes - s.gc_bytes;
    if available < GC_HEADER || count > (available - GC_HEADER) / GC_FIELD {
        return wtype::err_new(wtype::ErrorKind.ResourceLimit, "guest heap byte budget exceeded");
    }
    return wtype::err_ok();
}

// Command execution can ask for automatic collection. Check the budget
// while constructor operands (including descriptors) are still roots.
// Constant expressions have a private stack and use the explicit policy.
fn guest_payload(s: Store&, count: i64, array: bool) -> wtype::Error {
    if s.gc_trigger > 0 && s.gc_order.len > 0 && count <= (s.limits.max_gc_bytes-GC_HEADER)/GC_FIELD {
        let bytes = GC_HEADER+count*GC_FIELD;
        if bytes > s.gc_trigger-s.gc_bytes || bytes > s.limits.max_gc_bytes-s.gc_bytes ||
            (s.gc_order.len as u64) >= s.limits.max_table_elements {
            let _,err = store_collect(s);
            if !wtype::err_is_ok(err) { return err; }
            let growth = if s.gc_bytes > 8388608 { s.gc_bytes } else { 8388608 };
            s.gc_trigger = if growth > s.limits.max_gc_bytes-s.gc_bytes { s.limits.max_gc_bytes } else { s.gc_bytes+growth };
        }
    }
    return gc_check_payload(s,count,array);
}

fn gc_allocate(s: Store&, mod_id: i64, type_idx: u32, array: bool, fields: const wtype::Value[:],
    has_desc: bool, desc: wtype::RefVal, fill_count: i64 = 0) -> wtype::RefVal, wtype::Error {
    var count = fields.len;
    // A filled array has a single initializer to validate, but pays for every slot.
    if fill_count > 0 { count = fill_count; }
    let budget = gc_check_payload(s, count, array);
    if !wtype::err_is_ok(budget) { return wtype::RefVal {}, budget; }
    let limit = reserve_objects(s, 1);
    if !wtype::err_is_ok(limit) { return wtype::RefVal {}, limit; }
    if (s.gc_order.len as u64) >= s.limits.max_table_elements {
        return wtype::RefVal {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "guest heap object budget exceeded");
    }
    for v in fields {
        if v.kind == wtype::ValKind.Ref {
            let err = validate_reference(s, v.ref_val);
            if !wtype::err_is_ok(err) { return wtype::RefVal {}, err; }
        }
    }
    if has_desc {
        let err = gc_check(s, desc);
        if !wtype::err_is_ok(err) { return wtype::RefVal {}, err; }
    }
    var idx = s.gc_objs.len as u32;
    if s.gc_free.len > 0 { idx = s.gc_free.pop(); }
    else { s.gc_objs.push(GcObjRec {}); }
    let gen = s.gc_objs[idx].gen;
    s.gc_objs[idx] = GcObjRec { is_array: array, mod_id: mod_id, type_idx: type_idx, fields_start: s.gc_vals.len,
        fields_len: count, has_desc: has_desc, desc_ref: desc, gen: gen, alive: true, .. };
    s.gc_order.push(idx);
    if fill_count > 0 { s.gc_vals.resize(s.gc_vals.len + count, fields[0]); }
    else { s.gc_vals.append(fields); }
    s.gc_bytes += GC_HEADER + count * GC_FIELD;
    let kind = if array { wtype::RefKind.Array } else { wtype::RefKind.Struct };
    return wtype::RefVal { kind: kind, heap: wtype::heap_defined(type_idx), idx: idx, gen: gen, owner: s.store_id, .. }, wtype::err_ok();
}

fn gc_alloc_struct(eng: const Engine&, s: Store&, mod_id: i64, type_idx: u32, fields: const wtype::Value[:],
    has_desc: bool, desc: wtype::RefVal) -> wtype::RefVal, wtype::Error {
    if eng.engine_id != s.engine_id { return wtype::RefVal {}, wtype::err_new(wtype::ErrorKind.Host, "engine mismatch"); }
    return gc_allocate(s, mod_id, type_idx, false, fields, has_desc, desc);
}

fn gc_alloc_array(s: Store&, mod_id: i64, type_idx: u32, elems: const wtype::Value[:]) -> wtype::RefVal, wtype::Error {
    return gc_allocate(s, mod_id, type_idx, true, elems, false, wtype::RefVal {});
}

// The caller checks the guest payload before popping any rooted operands.
// Keep small arrays inline when a 4 KiB page would cost more than the values.
fn new_guest_array(s: Store&, mod_id: i64, ty: u32, n: i64, storage: wtype::StorageType,
    init: wtype::Value, fixed: const wtype::Value[:]) -> wtype::RefVal,wtype::Error {
    if storage.kind != wtype::StorageKind.I8 || n < BYTE_PAGE/GC_FIELD {
        if n == 0 || fixed.len != 0 { return gc_alloc_array(s,mod_id,ty,fixed); }
        let r,e = gc_allocate(s,mod_id,ty,true,[init],false,wtype::RefVal {},n);
        if wtype::err_is_ok(e) && init.kind != wtype::ValKind.Ref && wtype::storage_unpacked(storage).kind != wtype::ValKind.Ref {
            s.gc_objs[r.idx].numeric_array = true;
        }
        return r,e;
    }
    let budget = gc_check_payload(s,n,true);
    if !wtype::err_is_ok(budget) { return wtype::RefVal {},budget; }
    let r,err = gc_alloc_array(s,mod_id,ty,[]);
    if !wtype::err_is_ok(err) { return r,err; }
    let at = s.byte_pages.len;
    s.gc_objs[r.idx].byte_handle = BYTE_GUEST;
    s.gc_objs[r.idx].fields_start = at;
    s.gc_objs[r.idx].fields_len = n;
    s.gc_bytes += n*GC_FIELD;
    s.byte_pages.resize(at+byte_page_count(n),-1);
    let obj = s.gc_objs[r.idx];
    if fixed.len != 0 {
        for v,i in fixed { array_write(s,obj,i,v); }
    } else if (init.lo as! u8) != 0 {
        fill_bytes(s,obj,0,n,init.lo as! u8);
    }
    return r,err;
}

fn publish_value(s: Store&, v: wtype::Value) {
    if v.kind == wtype::ValKind.Ref && v.ref_val.kind != wtype::RefKind.Null { s.published.push(v); }
}

fn release_published(s: Store&, values: const wtype::Value[:]) {
    for v in values {
        for j in s.published.len {
            if s.published[j] == v { let _ = swap_remove(s.published, j); break; }
        }
    }
}

// Goose callers explicitly clone and release root registrations.
fn root_value(s: Store&, value: wtype::Value, object_only: bool = false) -> RootToken, wtype::Error {
    if object_only || value.kind == wtype::ValKind.Ref {
        let valid = if object_only && value.ref_val.kind != wtype::RefKind.Cont {
            gc_check(s, value.ref_val)
        } else { validate_reference(s, value.ref_val) };
        if !wtype::err_is_ok(valid) { return RootToken {}, valid; }
    }
    if !object_only && s.roots.len >= s.limits.max_gc_mark_work {
        var count: i64 = 0;
        for r in s.roots { if !r.object_only { count += 1; } }
        if count >= s.limits.max_gc_mark_work {
            return RootToken {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "host root limit");
        }
    }
    if s.root_serial == 0xffffffffffffffff {
        return RootToken {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "root identity exhaustion");
    }
    s.root_serial += 1;
    s.roots.push(RootEntry { id: s.root_serial, value: value, object_only: object_only, .. });
    return RootToken { store: s.store_id, id: s.root_serial }, wtype::err_ok();
}

fn gc_root(s: Store&, r: wtype::RefVal) -> RootToken, wtype::Error {
    return root_value(s, wtype::val_ref(r), true);
}

fn rooted_value(s: const Store&, token: RootToken) -> wtype::Value, wtype::Error {
    if token.store == s.store_id {
        for entry in s.roots {
            if entry.id == token.id { return entry.value,wtype::err_ok(); }
        }
    }
    return wtype::Value {},wtype::err_new(wtype::ErrorKind.Host,"invalid root");
}

fn clone_root(s: Store&, token: RootToken) -> RootToken, wtype::Error {
    for i in s.roots.len {
        if token.store == s.store_id && s.roots[i].id == token.id {
            s.roots[i].registrations += 1;
            return token, wtype::err_ok();
        }
    }
    return RootToken {}, wtype::err_new(wtype::ErrorKind.Host, "invalid root");
}

fn release_root(s: Store&, token: RootToken&) -> wtype::Error {
    for i in s.roots.len {
        if token.store == s.store_id && s.roots[i].id == token.id {
            s.roots[i].registrations -= 1;
            if s.roots[i].registrations == 0 { let _ = swap_remove(s.roots, i); }
            token = RootToken {};
            return wtype::err_ok();
        }
    }
    return wtype::err_new(wtype::ErrorKind.Host, "invalid root");
}

fn exception_value(s: const Store&, idx: u32) -> wtype::Value {
    wtype::val_ref(wtype::RefVal { kind: wtype::RefKind.Exn, heap: wtype::heap_abstract(wtype::HeapKind.Exn),
        idx: idx, gen: s.exns[idx].gen, owner: s.store_id, .. })
}

// Objects retain their slot and generation. Walking allocation order lets
// us close holes in the flat payload buffer without overwriting later data.
fn gc_sweep(s: Store&, marked: const u8[:]) -> CollectionStats {
    let count = s.gc_order.len;
    var live: i64 = 0;
    var next: i64 = 0;
    var pages: i64 = 0;
    var packed_bytes: i64 = 0;
    for i in count {
        let idx = s.gc_order[i];
        let obj = s.gc_objs[idx];
        if marked[idx] == 0 {
            if obj.byte_handle != 0 { byte_release(s,obj); }
            s.gc_objs[idx].alive = false;
            if obj.gen != 0xffffffffffffffff {
                s.gc_objs[idx].gen += 1;
                s.gc_free.push(idx);
            }
            continue;
        }
        s.gc_order[live] = idx;
        live += 1;
        if obj.byte_handle != 0 {
            let count_pages = byte_page_count(obj.fields_len);
            if obj.fields_start != pages {
                for j in count_pages { s.byte_pages[pages+j] = s.byte_pages[obj.fields_start+j]; }
                s.gc_objs[idx].fields_start = pages;
            }
            if (obj.byte_handle & BYTE_YOUNG) != 0 {
                let handle = byte_register(s,idx,false);
                s.gc_objs[idx].byte_handle = handle;
            }
            if obj.byte_handle == BYTE_GUEST { packed_bytes += GC_FIELD * obj.fields_len; }
            else { packed_bytes += obj.fields_len; }
            pages += count_pages;
            continue;
        }
        if obj.fields_start != next {
            s.gc_vals[next..next+obj.fields_len].move_from(s.gc_vals[obj.fields_start..obj.fields_start+obj.fields_len]);
            s.gc_objs[idx].fields_start = next;
        }
        next += obj.fields_len;
    }
    s.gc_order.resize(live, 0);
    s.gc_promoted = live;
    s.host_nursery_used = 0;
    s.gc_vals.resize(next, wtype::Value {});
    s.byte_pages.resize(pages,-1);
    s.byte_young.clear();
    s.gc_bytes = live * GC_HEADER + next * GC_FIELD + packed_bytes;
    return CollectionStats { live: live, reclaimed: count - live };
}

fn sweep_exceptions(s: Store&, marked: const u8[:]) {
    var live: i64 = 0;
    var next: i64 = 0;
    for i in s.exn_order.len {
        let idx = s.exn_order[i];
        let ex = s.exns[idx];
        if marked[idx] == 0 {
            s.exns[idx].alive = false;
            if ex.gen != 0xffffffffffffffff {
                s.exns[idx].gen += 1;
                s.exn_free.push(idx);
            }
            continue;
        }
        s.exn_order[live] = idx;
        live += 1;
        if ex.vals_start != next {
            for j in ex.vals_len { s.exn_vals[next + j] = s.exn_vals[ex.vals_start + j]; }
            s.exns[idx].vals_start = next;
        }
        next += ex.vals_len;
    }
    s.exn_order.resize(live, 0);
    s.exn_vals.resize(next, wtype::Value {});
}

// Trace exceptions and the heap together so cycles across the two arenas
// can die. All marks are temporary until the whole walk has succeeded.
fn retire_weak(s: Store&, slot: u32) {
    let gen = s.weak_entries[slot].generation;
    s.weak_entries[slot] = WeakEntry { generation: gen, .. };
    if gen != 0xffffffffffffffff {
        s.weak_entries[slot].generation += 1;
        s.weak_free.push(slot);
    }
}

// Temporary per-collection lists, indexed by object or external slot.
// A conditional edge moves from its owner to its key at most once.
struct ConditionalEdge {
    next: i64,
    key: wtype::RefVal,
    value: wtype::RefVal,
}

fn store_collect(s: Store&) -> CollectionStats, wtype::Error {
    var escaped = false;
    return trace_store(s, InstantiationCheckpoint {}, escaped);
}

// All survivors are promoted by each successful sweep. Since allocation
// order is stable, the old generation is a prefix of gc_order. Trace old
// objects for young references, retaining even unrooted old objects until
// the next major collection. External resources also wait for a major.
fn store_collect_minor(s: Store&) -> CollectionStats, wtype::Error {
    var escaped = false;
    return trace_store(s, InstantiationCheckpoint {}, escaped, true);
}

// During rollback only roots that existed before instantiation and values
// visible to the host count. Stop at an escaped function, tag or frame.
// This walk never sweeps or changes any registrations in rollback mode.
fn trace_store(s: Store&, cp: InstantiationCheckpoint, escaped: bool&, minor: bool = false) -> CollectionStats, wtype::Error {
    var objects: u8[>..] = [];
    var exceptions: u8[>..] = [];
    var continuations: u8[>..] = [];
    var external: u8[>..] = [];
    external.resize(s.externs.len, 0);
    objects.resize(s.gc_objs.len, 0);
    exceptions.resize(s.exns.len, 0);
    continuations.resize(s.conts.len, 0);
    var pending: wtype::RefVal[>..] = [];
    var waiting: i64[>..] = [];
    var edges: ConditionalEdge[>..] = [];
    var maps: u32[>..] = [];
    let cap = s.limits.max_gc_mark_work;
    var remaining = cap;
    var providers = cap;
    var registrations = cap;
    // The helpers answer false to end the trace with this result. A nonlocal
    // return here would add an unwind check after every call in the program.
    let none = CollectionStats {};
    var ended = wtype::err_ok();
    fn charge(work: i64) -> bool {
        if work > remaining {
            ended = wtype::err_new(wtype::ErrorKind.ResourceLimit, "GC mark work limit");
            return false;
        }
        remaining -= work;
        return true;
    }
    // Rollback has one budget for roots and pending references. Count
    // attempts before deduplication, even when a prior visit marked the
    // object. Collection instead charges for each distinct object and
    // all its fields, with separate bounds for roots and providers.
    fn pending_ref(r: wtype::RefVal) -> bool {
        gc_ref(r) || r.kind == wtype::RefKind.Cont || r.kind == wtype::RefKind.Exn
    }
    fn enqueue(r: wtype::RefVal) -> bool {
        if cp.exposed && pending_ref(r) && !charge(1) { return false; }
        if cp.exposed && r.kind == wtype::RefKind.Func && r.idx >= cp.funcs {
            escaped = true;
            return false;
        }
        if r.kind == wtype::RefKind.Extern {
            if !external_valid(s, r) {
                ended = wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle");
                return false;
            }
            if external[r.idx] != 0 { return true; }
            external[r.idx] = 1;
            if waiting.len > 0 && waiting[objects.len+r.idx] >= 0 { pending.push(r); }
            return true;
        }
        if gc_ref(r) {
            let valid = gc_check(s, r);
            if !wtype::err_is_ok(valid) { ended = valid; return false; }
            if objects[r.idx] != 0 { return true; }
            if !cp.exposed && !charge(1) { return false; }
            objects[r.idx] = 1;
        } else if r.kind == wtype::RefKind.Exn {
            if !exception_valid(s, r) {
                ended = wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle");
                return false;
            }
            if exceptions[r.idx] != 0 { return true; }
            exceptions[r.idx] = 1;
        } else if r.kind == wtype::RefKind.Cont {
            if !continuation_valid(s, r) {
                ended = wtype::err_new(wtype::ErrorKind.Host, "stale continuation");
                return false;
            }
            if continuations[r.idx] != 0 { return true; }
            if !cp.exposed && !charge(1) { return false; }
            continuations[r.idx] = 1;
            objects[s.conts[r.idx].gc_slot] = 1;
        } else { return true; }
        pending.push(r);
        return true;
    }
    fn child(r: wtype::RefVal) -> bool {
        // A function in a root is checked immediately. A function
        // reached via a payload is a separate pending reference.
        if cp.exposed && r.kind == wtype::RefKind.Func && !charge(1) { return false; }
        return enqueue(r);
    }
    fn marked(r: wtype::RefVal) -> bool {
        if gc_ref(r) { return objects[r.idx] != 0; }
        if r.kind == wtype::RefKind.Extern { return external[r.idx] != 0; }
        return r.kind == wtype::RefKind.I31;
    }
    fn mark_slot(r: wtype::RefVal) -> i64 {
        return if r.kind == wtype::RefKind.Extern { objects.len+r.idx } else { r.idx as i64 };
    }
    fn conditional(owner: wtype::RefVal, key: wtype::RefVal, value: wtype::RefVal) -> bool {
        if key.kind == wtype::RefKind.Null || value.kind == wtype::RefKind.Null || value.kind == wtype::RefKind.I31 { return true; }
        let missing = if !marked(owner) { owner } else { key };
        if marked(missing) { return enqueue(value); }
        if waiting.len == 0 { waiting.resize(objects.len+external.len,-1); }
        let slot = mark_slot(missing);
        edges.push(ConditionalEdge { waiting[slot],key,value });
        waiting[slot] = edges.len-1;
        return true;
    }
    fn provider(v: wtype::Value) -> bool {
        if cp.exposed && !charge(1) { return false; }
        if v.kind != wtype::ValKind.Ref { return true; }
        if providers == 0 {
            ended = wtype::err_new(wtype::ErrorKind.ResourceLimit, "GC root provider work limit");
            return false;
        }
        providers -= 1;
        return enqueue(v.ref_val);
    }
    for v in s.active_roots { if !provider(v) { return none, ended; } }
    for v in s.published { if !provider(v) { return none, ended; } }
    for root in s.roots {
        if root.object_only {
            if registrations == 0 {
                return none, wtype::err_new(wtype::ErrorKind.ResourceLimit, "GC root work limit");
            }
            registrations -= 1;
        } else if !provider(root.value) { return none, ended; }
    }
    let globals = if cp.exposed { cp.globals } else { s.globals.len };
    let tables = if cp.exposed { cp.tables } else { s.tables.len };
    let elems = if cp.exposed { cp.elems } else { s.elems.len };
    for i in globals { if !provider(s.globals[i].val) { return none, ended; } }
    for i in tables {
        let t = s.tables[i];
        for j in 0..t.ty.limits.min as i64 { if !provider(wtype::val_ref(s.table_slots[t.slots_start + j])) { return none, ended; } }
    }
    for i in elems {
        let e = s.elems[i];
        if e.dropped { continue; }
        for j in e.len { if !provider(wtype::val_ref(s.elem_vals[e.start + j])) { return none, ended; } }
    }
    for w in s.waiters {
        for j in w.parked_len { if !provider(s.parked_values[w.parked_start + j]) { return none, ended; } }
    }
    // Only references from guest stacks and locals are active roots.
    for v in s.stack { if v.kind == wtype::ValKind.Ref && !provider(v) { return none, ended; } }
    for v in s.locals { if v.kind == wtype::ValKind.Ref && !provider(v) { return none, ended; } }
    for root in s.roots {
        if root.object_only && !(charge(1) && enqueue(root.value.ref_val)) { return none, ended; }
    }
    if minor {
        for j in s.gc_promoted {
            let idx = s.gc_order[j];
            let obj = s.gc_objs[idx];
            if obj.continuation { objects[idx] = 1; continue; }
            let kind = if obj.is_array { wtype::RefKind.Array } else { wtype::RefKind.Struct };
            if !enqueue(wtype::RefVal { kind: kind, idx: idx, gen: obj.gen, owner: s.store_id, .. }) { return none, ended; }
        }
        // Oversized byte arrays bypass the nursery on allocation.
        for j in s.gc_promoted..s.gc_order.len {
            let idx = s.gc_order[j];
            let h = s.gc_objs[idx].byte_handle;
            if h != 0 && h != BYTE_GUEST && (h & BYTE_YOUNG) == 0 { objects[idx] = 1; }
        }
        for c,i in s.conts {
            if c.alive && objects[c.gc_slot] != 0 {
                if !enqueue(wtype::RefVal { kind: wtype::RefKind.Cont, idx: i as u32, gen: c.gen, owner: s.store_id, .. }) { return none, ended; }
            }
        }
    }
    for entry in s.weak_entries {
        if !entry.live { continue; }
        if !charge(1) { return none, ended; }
        if !entry.weak && !conditional(entry.owner,entry.key,entry.value) { return none, ended; }
    }
    while pending.len > 0 {
        let r = pending.pop();
        if waiting.len > 0 && (gc_ref(r) || r.kind == wtype::RefKind.Extern) {
            let slot = mark_slot(r);
            var head = waiting[slot];
            waiting[slot] = -1;
            while head >= 0 {
                let edge = edges[head];
                head = edge.next;
                if !conditional(r,edge.key,edge.value) { return none, ended; }
            }
        }
        if r.kind == wtype::RefKind.Extern { continue; }
        if r.kind == wtype::RefKind.Exn {
            let ex = s.exns[r.idx];
            if cp.exposed && (ex.serial > cp.exceptions || ex.tag_addr >= cp.tags) {
                escaped = true;
                return CollectionStats {}, wtype::err_ok();
            }
            for j in ex.vals_len {
                let v = s.exn_vals[ex.vals_start + j];
                if v.kind == wtype::ValKind.Ref && !child(v.ref_val) { return none, ended; }
            }
        } else if r.kind == wtype::RefKind.Cont {
            let c = s.conts[r.idx];
            if c.used { continue; }
            if cp.exposed {
                if c.func_addr >= cp.funcs { escaped = true; return CollectionStats {}, wtype::err_ok(); }
                for i in c.saved_frames_len {
                    let f = s.cont_frames[c.saved_frames_start + i];
                    if f.inst_id >= cp.instances || f.func_addr >= cp.funcs {
                        escaped = true;
                        return CollectionStats {}, wtype::err_ok();
                    }
                }
            }
            let roots = s.gc_objs[c.gc_slot];
            if !cp.exposed && !charge(roots.fields_len) { return none, ended; }
            for j in roots.fields_len {
                let ref = s.gc_vals[roots.fields_start + j].ref_val;
                // The continuation registry and its GC wrapper both
                // expose the captured references to the rollback walk.
                if cp.exposed {
                    if (pending_ref(ref) || ref.kind == wtype::RefKind.Func) && !charge(1) { return none, ended; }
                } else if (gc_ref(ref) || ref.kind == wtype::RefKind.Cont) && !charge(1) { return none, ended; }
                if !child(ref) { return none, ended; }
            }
        } else {
            let obj = s.gc_objs[r.idx];
            if obj.byte_handle != 0 {
                if obj.byte_handle == BYTE_GUEST && !cp.exposed && !charge(obj.fields_len) { return none, ended; }
                continue;
            }
            if !cp.exposed && !charge(obj.fields_len) { return none, ended; }
            // The mark budget still accounts for every slot.
            if obj.numeric_array { continue; }
            if obj.weak_table {
                maps.push(r.idx);
                for j in (obj.fields_len/2) {
                    let pos = obj.fields_start+2*j;
                    if !conditional(r,s.gc_vals[pos].ref_val,s.gc_vals[pos+1].ref_val) { return none, ended; }
                }
                continue;
            }
            for j in obj.fields_len {
                let at = obj.fields_start+j;
                if s.gc_vals[at].kind != wtype::ValKind.Ref { continue; }
                let kind = s.gc_vals[at].ref_val.kind;
                if kind == wtype::RefKind.Null || kind == wtype::RefKind.I31 { continue; }
                let child_ref = s.gc_vals[at].ref_val;
                if !cp.exposed && (gc_ref(child_ref) || kind == wtype::RefKind.Cont) && !charge(1) { return none, ended; }
                if !child(child_ref) { return none, ended; }
            }
            if obj.has_desc {
                if !cp.exposed && !charge(1) { return none, ended; }
                if !child(obj.desc_ref) { return none, ended; }
            }
        }
    }
    if cp.exposed { return CollectionStats {}, wtype::err_ok(); }
    // Only retire handles and clear fields after the fixed point. Failed
    // traces must leave the entire heap, including host resources, intact.
    for entry,i in s.weak_entries {
        if entry.live && (!marked(entry.owner) || !marked(entry.key)) { retire_weak(s,i as u32); }
    }
    for idx in maps {
        let obj = s.gc_objs[idx];
        for j in (obj.fields_len/2) {
            let pos = obj.fields_start+2*j;
            if !marked(s.gc_vals[pos].ref_val) {
                let null_ref = wtype::val_ref(wtype::ref_null(wtype::heap_abstract(wtype::HeapKind.None)));
                s.gc_vals[pos] = null_ref;
                s.gc_vals[pos+1] = null_ref;
            }
        }
    }
    if minor { s.gc_minor_count += 1; }
    else {
        s.gc_major_count += 1;
        for i in s.externs.len {
            if s.externs[i].alive && external[i] == 0 { retire_external(s, i); }
        }
    }
    sweep_exceptions(s, exceptions);
    sweep_continuations(s, continuations);
    let stats = gc_sweep(s,objects);
    if !minor && s.host_nursery_limit > 0 && s.byte_data.len/2 > s.host_nursery_limit
        && s.byte_free.len*BYTE_PAGE >= s.byte_data.len/2 {
        reclaim_inactive_gc_space(s);
    }
    return stats,wtype::err_ok();
}

fn gc_copy_fields(s: Store&, src: wtype::RefVal, from: i64, end: i64,
    dst: wtype::RefVal, to: i64, limit: i64) -> wtype::Error {
    let a = gc_check(s, src);
    if !wtype::err_is_ok(a) { return a; }
    let b = gc_check(s, dst);
    if !wtype::err_is_ok(b) { return b; }
    let x = s.gc_objs[src.idx];
    let y = s.gc_objs[dst.idx];
    if from < 0 || from > end || end > x.fields_len || to < 0 || to > limit
        || limit > y.fields_len || end - from != limit - to {
        return wtype::err_trap(wtype::TrapCode.Other, "out of bounds array access");
    }
    let n = end - from;
    if x.byte_handle == 0 && y.byte_handle == 0 {
        // This low-level copy also accepts untyped host objects.
        if n > 0 && y.numeric_array && !x.numeric_array { s.gc_objs[dst.idx].numeric_array = false; }
        let start = x.fields_start + from;
        let dest = y.fields_start + to;
        s.gc_vals[dest..dest+n].move_from(s.gc_vals[start..start+n]);
    } else if x.byte_handle != 0 && y.byte_handle != 0 {
        copy_bytes_paged(s,x,from,y,to,n);
    } else if dst.idx == src.idx && to > from {
        var i = n;
        while i > 0 {
            i -= 1;
            let v = array_read(s,x,from+i);
            array_write(s,y,to+i,v);
        }
    } else {
        for i in n {
            let v = array_read(s,x,from+i);
            array_write(s,y,to+i,v);
        }
    }
    return wtype::err_ok();
}

fn traceable(v: wtype::Value) -> bool {
    v.kind == wtype::ValKind.Ref && v.ref_val.kind != wtype::RefKind.Null && v.ref_val.kind != wtype::RefKind.I31
}

fn continuation_bytes(s: const Store&) -> i64 {
    let counters = s.perf;
    if counters {
        // The reference scans live entries when queried. The normal
        // Goose path maintains the sum incrementally on reserve/release.
        var bytes: i64 = 0;
        for c in s.conts {
            if !c.alive { continue; }
            counter_add(counters.continuation_scan_entries,1);
            bytes += continuation_storage(c);
        }
        assert(bytes == s.retained_continuation_bytes);
    }
    return s.retained_continuation_bytes;
}

fn continuation_storage(c: ContRec) -> i64 {
    return c.header_bytes + c.segment_bytes + 32*c.bound_capacity;
}

// A consumed handle is still a valid GC identity. Its signature survives
// until collection, but bind and resume transfer ownership of the body.
fn consume_continuation(s: Store&, idx: u32, initial_throw: bool = false) {
    s.retained_continuation_bytes -= s.conts[idx].segment_bytes;
    s.conts[idx].segment_bytes = 0;
    // An exception injected before the first instruction discards the
    // start function without transferring the bound argument buffer.
    if !initial_throw {
        s.retained_continuation_bytes -= 32*s.conts[idx].bound_capacity;
        s.conts[idx].bound_capacity = 0;
    }
    s.conts[idx].used = true;
}

// Reserve the GC object before consuming a continuation or detaching frames.
// Only references in the captured values contribute to its payload charge.
fn reserve_continuation(s: Store&, rec: ContRec, first: const wtype::Value[:],
    second: const wtype::Value[:]) -> u32, wtype::Error {
    var count: i64 = 0;
    for v in first { if traceable(v) { count += 1; } }
    for v in second { if traceable(v) { count += 1; } }
    let budget = gc_check_payload(s, count, false);
    if !wtype::err_is_ok(budget) { return 0, budget; }
    var roots: wtype::Value[>..] = [];
    for v in first { if traceable(v) { roots.push(v); } }
    for v in second { if traceable(v) { roots.push(v); } }
    let obj, err = gc_allocate(s, rec.mod_id, rec.type_idx, false, roots, false, wtype::RefVal {});
    if !wtype::err_is_ok(err) { return 0, err; }
    s.gc_objs[obj.idx].continuation = true;
    var c = rec;
    c.gc_slot = obj.idx;
    var idx = s.conts.len as u32;
    if s.cont_free.len > 0 { idx = s.cont_free.pop(); }
    else { s.conts.push(ContRec {}); }
    c.gen = s.conts[idx].gen;
    s.conts[idx] = c;
    s.retained_continuation_bytes += continuation_storage(c);
    return idx, wtype::err_ok();
}

fn sweep_continuations(s: Store&, marked: const u8[:]) {
    for i in s.conts.len {
        let c = s.conts[i];
        if !c.alive { continue; }
        if marked[i] == 0 {
            s.conts[i].alive = false;
            if c.gen != 0xffffffffffffffff {
                s.conts[i].gen += 1;
                s.cont_free.push(i as u32);
            }
            continue;
        }
    }
    compact_continuations(s);
}

fn compact_continuations(s: Store&) {
    // Binding transfers a prior segment to a newer identity. The saved
    // ranges are therefore not ordered by slot, so rebuild into fresh buffers.
    if s.conts.len == 0 { return; }
    var vals: wtype::Value[>..] = [];
    var frames: CallFrame[>..] = [];
    var labels: LabelFrame[>..] = [];
    s.retained_continuation_bytes = 0;
    for i in s.conts.len {
        let c = s.conts[i];
        if !c.alive { continue; }
        s.retained_continuation_bytes += continuation_storage(c);
        if c.used { continue; }
        s.conts[i].bound_start = vals.len;
        vals.append(s.cont_vals[c.bound_start..c.bound_start + c.bound_len]);
        s.conts[i].saved_stack_start = vals.len;
        vals.append(s.cont_vals[c.saved_stack_start..c.saved_stack_start + c.saved_stack_len]);
        s.conts[i].saved_locals_start = vals.len;
        vals.append(s.cont_vals[c.saved_locals_start..c.saved_locals_start + c.saved_locals_len]);
        s.conts[i].saved_frames_start = frames.len;
        frames.append(s.cont_frames[c.saved_frames_start..c.saved_frames_start + c.saved_frames_len]);
        s.conts[i].saved_labels_start = labels.len;
        labels.append(s.cont_labels[c.saved_labels_start..c.saved_labels_start + c.saved_labels_len]);
    }
    s.cont_vals.clear();
    s.cont_vals.append(vals);
    s.cont_frames.clear();
    s.cont_frames.append(frames);
    s.cont_labels.clear();
    s.cont_labels.append(labels);
}

fn store_collect_with_release<Release>(s: Store&) -> CollectionStats, wtype::Error {
    let stats, err = store_collect(s);
    if wtype::err_is_ok(err) {
        drain_external_releases(s) { id, resource => Release(id, resource) };
    }
    return stats, err;
}
