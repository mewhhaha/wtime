namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;
import runtime.gc;

// Defined types require a module context. Always check ownership first,
// even when a value cannot match the requested abstract heap type.
fn reference_matches(s: const Store&, v: wtype::Value, heap: wtype::HeapType) -> bool, wtype::Error {
    if v.kind == wtype::ValKind.Ref {
        let valid = validate_reference(s,v.ref_val);
        if !wtype::err_is_ok(valid) { return false,valid; }
    }
    if heap.kind == wtype::HeapKind.Defined || heap.kind == wtype::HeapKind.ExactDefined {
        return false,wtype::err_new(wtype::ErrorKind.Host,"defined reflection requires a module type context");
    }
    let counters = s.perf;
    if counters { counter_add(counters.subtype_probes,1); }
    return v.kind == wtype::ValKind.Ref && abstract_ref_matches(v.ref_val,heap.kind),wtype::err_ok();
}

// Host-created resources have no module type context. Guest definitions
// instead use the validated module types and initializers during linking.
fn store_create_memory(s: Store&, ty: wtype::MemoryType) -> HostHandle, wtype::Error {
    let budget = reserve_objects(s, 1);
    if !wtype::err_is_ok(budget) { return HostHandle {}, budget; }
    if (ty.shared && !s.features.threads)
        || (ty.index_type == wtype::IndexType.I64 && !s.features.memory64)
        || (ty.page_size_log2 != 16 && !s.features.custom_page_sizes) {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.DisabledFeature, "host memory feature disabled");
    }
    if ty.shared && !ty.limits.has_max {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "shared memory requires maximum");
    }
    if (ty.page_size_log2 != 16 && ty.page_size_log2 != 0)
        || !wtype::limits_is_valid(ty.limits) || ty.limits.min > s.limits.max_memory_pages {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "memory limits");
    }
    if ty.limits.min > (0xffffffffffffffff as u64) >> ty.page_size_log2 {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "memory size");
    }
    let bytes = ty.limits.min << ty.page_size_log2;
    if bytes > s.limits.max_store_memory_bytes - s.total_mem_bytes {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "Store memory byte budget");
    }
    if bytes > s.limits.max_memory_bytes {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "memory byte limit");
    }
    let addr, err = mem_alloc(s, ty);
    if !wtype::err_is_ok(err) { return HostHandle {}, err; }
    return handle(s, wtype::ExternalKind.Memory, addr), err;
}

fn store_read_memory(s: const Store&, h: HostHandle, offset: u64, len: u64, out: u8[>..]&) -> wtype::Error {
    let counters = s.perf;
    if counters { counter_add(counters.read_vec_operations,1); }
    if !handle_valid(s, h, wtype::ExternalKind.Memory, s.mems.len) {
        return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle");
    }
    return mem_read_slice(s, h.addr, offset, len, out);
}

fn store_write_memory(s: Store&, h: HostHandle, offset: u64, data: const u8[:]) -> wtype::Error {
    if !handle_valid(s, h, wtype::ExternalKind.Memory, s.mems.len) {
        return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle");
    }
    return mem_write_slice(s, h.addr, offset, data);
}

fn store_create_table(s: Store&, ty: wtype::TableType) -> HostHandle, wtype::Error {
    let kind = ty.element.heap.kind;
    if kind == wtype::HeapKind.Defined || kind == wtype::HeapKind.ExactDefined {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "host table requires an abstract reference type");
    }
    let budget = reserve_objects(s, 1);
    if !wtype::err_is_ok(budget) { return HostHandle {}, budget; }
    if (ty.index_type == wtype::IndexType.I64 && !s.features.memory64)
        || (kind != wtype::HeapKind.Func && !s.features.reference_types) {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.DisabledFeature, "host table feature disabled");
    }
    if !ty.element.nullable { return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "table element has no default value"); }
    if !wtype::limits_is_valid(ty.limits) || ty.limits.min > s.limits.max_table_elements {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "table limits");
    }
    if ty.limits.min > s.limits.max_store_table_elements - s.total_table_elems {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.ResourceLimit, "Store table budget");
    }
    let addr, err = table_alloc(s, ty, wtype::ref_null(ty.element.heap));
    if !wtype::err_is_ok(err) { return HostHandle {}, err; }
    return handle(s, wtype::ExternalKind.Table, addr), err;
}

fn store_read_table(s: const Store&, table: HostHandle, index: u64) -> wtype::Value, wtype::Error {
    if !handle_valid(s, table, wtype::ExternalKind.Table, s.tables.len) { return wtype::Value {}, wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    let rv, err = table_get(s, table.addr, index);
    return wtype::val_ref(rv), err;
}

fn store_write_table(eng: const Engine&, s: Store&, table: HostHandle, index: u64, v: wtype::Value) -> wtype::Error {
    if s.engine_id != eng.engine_id || !handle_valid(s, table, wtype::ExternalKind.Table, s.tables.len) { return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    let t = s.tables[table.addr];
    let valid = validate_value(s,v);
    if !wtype::err_is_ok(valid) { return valid; }
    if !validated_value_matches(eng, s, t.mod_id, v, wtype::vt_ref(t.ty.element)) {
        return wtype::err_new(wtype::ErrorKind.Host, "table value type mismatch");
    }
    return table_set(s, table.addr, index, v.ref_val);
}

fn store_create_global(eng: const Engine&, s: Store&, ty: wtype::GlobalType, v: wtype::Value) -> HostHandle, wtype::Error {
    if s.engine_id != eng.engine_id { return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "store belongs to another engine"); }
    if ty.value.kind == wtype::ValKind.Ref {
        let kind = ty.value.ref_type.heap.kind;
        if kind == wtype::HeapKind.Defined || kind == wtype::HeapKind.ExactDefined {
            return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "host global requires an abstract reference type");
        }
    }
    let budget = reserve_objects(s, 1);
    if !wtype::err_is_ok(budget) { return HostHandle {}, budget; }
    let valid = validate_value(s,v);
    if !wtype::err_is_ok(valid) { return HostHandle {},valid; }
    if !validated_value_matches(eng, s, -1, v, ty.value) { return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "global type mismatch"); }
    let addr = s.globals.len as u32;
    s.globals.push(GlobalInst { generation: s.slot_generation, mod_id: -1, ty: ty, val: v });
    return handle(s, wtype::ExternalKind.Global, addr), wtype::err_ok();
}

fn store_get_global(s: const Store&, h: HostHandle) -> wtype::Value, wtype::Error {
    if !handle_valid(s, h, wtype::ExternalKind.Global, s.globals.len) { return wtype::Value {}, wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    return s.globals[h.addr].val, wtype::err_ok();
}

fn store_set_global(eng: const Engine&, s: Store&, h: HostHandle, v: wtype::Value) -> wtype::Error {
    let valid = validate_value(s,v);
    if !wtype::err_is_ok(valid) { return valid; }
    if s.engine_id != eng.engine_id || !handle_valid(s, h, wtype::ExternalKind.Global, s.globals.len) { return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    let g = s.globals[h.addr];
    if !g.ty.mutable || !validated_value_matches(eng, s, g.mod_id, v, g.ty.value) {
        return wtype::err_new(wtype::ErrorKind.Host, "global type or mutability mismatch");
    }
    s.globals[h.addr].val = v;
    return wtype::err_ok();
}

fn store_create_tag(s: Store&, params: const wtype::ValType[:], results: const wtype::ValType[:]) -> HostHandle, wtype::Error {
    for j in params.len + results.len {
        let v = if j < params.len { params[j] } else { results[j - params.len] };
        let h = v.ref_type.heap.kind;
        if v.kind == wtype::ValKind.Ref && (h == wtype::HeapKind.Defined || h == wtype::HeapKind.ExactDefined) {
            return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "concrete tag references require create_module_tag");
        }
    }
    if !s.features.exception_handling && !s.features.stack_switching {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.DisabledFeature, "host tag feature disabled");
    }
    let budget = reserve_objects(s, 1);
    if !wtype::err_is_ok(budget) { return HostHandle {}, budget; }
    if results.len > 0 && !s.features.stack_switching {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "tag type must have no results");
    }
    let base = s.host_val_types.len;
    s.host_val_types.append(params);
    s.host_val_types.append(results);
    let st = wtype::SubTypeRec { start1: base, len1: params.len, start2: base + params.len, len2: results.len, .. };
    let addr = s.tags.len as u32;
    s.tags.push(TagInst { generation: s.slot_generation, host_signature: st, .. });
    return handle(s, wtype::ExternalKind.Tag, addr), wtype::err_ok();
}

fn store_create_module_tag(eng: const Engine&, s: Store&, m: ModuleHandle, type_idx: u32) -> HostHandle, wtype::Error {
    if !module_handle_valid(eng,m) {
        return HostHandle {},wtype::err_new(wtype::ErrorKind.Host,"tag module engine mismatch");
    }
    return store_create_module_tag(eng,s,m.index,type_idx);
}

fn store_create_module_tag(eng: const Engine&, s: Store&, mod_id: i64, type_idx: u32) -> HostHandle, wtype::Error {
    if s.engine_id != eng.engine_id { return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "tag module engine mismatch"); }
    if !s.features.exception_handling && !s.features.stack_switching {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.DisabledFeature, "host tag feature disabled");
    }
    if mod_id < 0 || mod_id >= eng.modules.len || type_idx >= eng.modules[mod_id].subtypes_len {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "tag type index");
    }
    let st = eng_subtype(eng, mod_id, type_idx);
    if st.comp_kind != wtype::CompositeKind.Func {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "tag requires function type");
    }
    if st.len2 > 0 && !s.features.stack_switching {
        return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "tag results disabled");
    }
    let budget = reserve_objects(s, 1);
    if !wtype::err_is_ok(budget) { return HostHandle {}, budget; }
    let addr = s.tags.len as u32;
    s.tags.push(TagInst { generation: s.slot_generation, mod_id: mod_id, type_idx: type_idx, .. });
    return handle(s, wtype::ExternalKind.Tag, addr), wtype::err_ok();
}

fn store_create_exception(eng: const Engine&, s: Store&, tag: HostHandle, payload: const wtype::Value[:]) -> wtype::RefVal, wtype::Error {
    if eng.engine_id != s.engine_id {
        return wtype::RefVal {}, wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle");
    }
    let idx, e = allocate_tag_exception(eng, s, tag, payload);
    if !wtype::err_is_ok(e) { return wtype::RefVal {}, e; }
    let v = exception_value(s, idx);
    publish_value(s, v);
    return v.ref_val, wtype::err_ok();
}

fn store_exception_tag(s: const Store&, r: wtype::RefVal) -> HostHandle, wtype::Error {
    if !exception_valid(s, r) { return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    return handle(s, wtype::ExternalKind.Tag, s.exns[r.idx].tag_addr), wtype::err_ok();
}

fn store_exception_payload(s: const Store&, r: wtype::RefVal, out: wtype::Value[>..]&) -> wtype::Error {
    if !exception_valid(s, r) { return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    let ex = s.exns[r.idx];
    out.append(s.exn_vals[ex.vals_start..ex.vals_start + ex.vals_len]);
    return wtype::err_ok();
}
