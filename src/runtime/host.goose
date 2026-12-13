namespace wrt;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;

// Host handles keep identical numeric slots in different stores distinct.
// The guest interpreter uses the local address after checking the handle.
struct HostHandle {
    store: u64 = 0,
    kind: wtype::ExternalKind = wtype::ExternalKind.Func,
    addr: u32 = 0,
}

fn handle(s: const Store&, kind: wtype::ExternalKind, addr: u32) -> HostHandle {
    HostHandle { store: s.store_id, kind: kind, addr: addr }
}

fn handle_valid(s: const Store&, h: HostHandle, kind: wtype::ExternalKind, len: i64) -> bool {
    h.store == s.store_id && h.kind == kind && h.addr < len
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
    if !value_matches(eng, s, t.mod_id, v, wtype::vt_ref(t.ty.element)) {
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
    if !value_matches(eng, s, -1, v, ty.value) { return HostHandle {}, wtype::err_new(wtype::ErrorKind.Host, "global type mismatch"); }
    let addr = s.globals.len as u32;
    s.globals.push(GlobalInst { mod_id: -1, ty: ty, val: v });
    return handle(s, wtype::ExternalKind.Global, addr), wtype::err_ok();
}

fn store_get_global(s: const Store&, h: HostHandle) -> wtype::Value, wtype::Error {
    if !handle_valid(s, h, wtype::ExternalKind.Global, s.globals.len) { return wtype::Value {}, wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    return s.globals[h.addr].val, wtype::err_ok();
}

fn store_set_global(eng: const Engine&, s: Store&, h: HostHandle, v: wtype::Value) -> wtype::Error {
    if s.engine_id != eng.engine_id || !handle_valid(s, h, wtype::ExternalKind.Global, s.globals.len) { return wtype::err_new(wtype::ErrorKind.Host, "foreign or stale handle"); }
    let g = s.globals[h.addr];
    if !g.ty.mutable || !value_matches(eng, s, g.mod_id, v, g.ty.value) {
        return wtype::err_new(wtype::ErrorKind.Host, "global type or mutability mismatch");
    }
    s.globals[h.addr].val = v;
    return wtype::err_ok();
}
