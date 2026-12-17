namespace wrt;

import std;
import binary;
import types.types;
import types.error;
import runtime.canonical;
import runtime.store;
import runtime.packed;
import runtime.gc;
import runtime.host_gc;
import runtime.digest;

// WTSN0001 v3, x64 Store ABI 5. This interface handles host-created
// structs and arrays without instances. The supplied module describes
// their canonical types in the same Engine on capture and restore.
struct HostObject {
    at: i64,
    type_idx: u32,
    count: i64,
    array: bool,
    bytes: bool,
}

fn host_snapshot_error() -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host,"invalid or unsupported host heap snapshot");
}

fn host_snapshot_store(eng: const Engine&, m: ModuleHandle, s: const Store&) -> bool {
    return module_handle_valid(eng,m) && s.engine_id == eng.engine_id && s.instances.len == 0 &&
        s.tables.len == 0 && s.mems.len == 0 && s.globals.len == 0 && s.tags.len == 0 &&
        s.funcs.len == 0 && s.exn_order.len == 0 && s.active_roots.len == 0 &&
        s.extern_live == 0 && s.weak_entries.len == 0 && s.conts.len == 0;
}

fn host_field_pos(pos: i64, width: i64) -> i64 {
    let mask = if width == 16 { 7 } else { width-1 };
    return (pos+mask)& ~mask;
}

// Compressed nullable anyref/eqref fields can point to any array or
// struct in this heap. Other reference families require separate maps.
fn host_object_size(eng: const Engine&, ty: wtype::SubTypeRec, n: i64) -> i64 {
    let array = ty.comp_kind == wtype::CompositeKind.Array;
    if ty.has_descriptor || ty.has_describes || (!array && ty.comp_kind != wtype::CompositeKind.Struct) { return 0; }
    var pos: i64 = 8;
    for i in ty.len1 {
        let st = eng.pool.fields[ty.start1+i].storage;
        if st.kind == wtype::StorageKind.Val && st.val_type.kind == wtype::ValKind.Ref {
            let r = st.val_type.ref_type;
            if !r.nullable || (r.heap.kind != wtype::HeapKind.Any && r.heap.kind != wtype::HeapKind.Eq) { return 0; }
        }
        let width = field_width(st);
        pos = host_field_pos(pos,width)+width*(if array { n } else { 1 });
    }
    return (pos+7)& -8;
}

fn host_card(cards: u16[>..]&, at: i64) {
    let card = (at+64)/512;
    if card >= cards.len {
        cards.resize(card+1,0xffff);
        cards[card] = ((at+64)%512) as u16;
    }
}

fn capture_host_roots(eng: const Engine&, m: ModuleHandle, s: Store&, roots: const RootToken[:],
                      out: u8[>..]&) -> wtype::Error {
    if !host_snapshot_store(eng,m,s) || out.len != 0 || roots.len > s.limits.max_gc_mark_work {
        return host_snapshot_error();
    }
    var ids: u32[>..] = [];
    for t in roots {
        let r,e = root_ref(s,t);
        if !wtype::err_is_ok(e) || !gc_ref(r) { return host_snapshot_error(); }
        ids.push(r.idx);
    }
    let _,collected = store_collect(s);
    if !wtype::err_is_ok(collected) { return collected; }
    var offsets: i64[>..] = [];
    offsets.resize(s.gc_objs.len,-1);
    var cards: u16[>..] = [];
    var size: i64 = 0;
    for idx in s.gc_order {
        let obj = s.gc_objs[idx];
        if obj.mod_id != m.index || obj.continuation || obj.type_idx >= eng.modules[m.index].subtypes_len {
            return host_snapshot_error();
        }
        let ty = eng_subtype(eng,m.index,obj.type_idx);
        let n = host_object_size(eng,ty,obj.fields_len);
        if n == 0 || size+n > 0xffffffff || obj.is_array != (ty.comp_kind == wtype::CompositeKind.Array) ||
           (!obj.is_array && obj.fields_len != ty.len1) { return host_snapshot_error(); }
        offsets[idx] = size;
        host_card(cards,size);
        size += n;
    }
    var data: u8[>..] = [];
    data.append("WTSN0001");
    binary::write_u32le(data,3);
    binary::write_u32le(data,5);
    data.push(1);
    // Relative compressed references need the 64-byte cage prefix,
    // never a pointer into this process.
    binary::write_u64le(data,if size == 0 { 0 } else { 0x200000040 });
    binary::write_u32le(data,size as u32);
    for idx in s.gc_order {
        let obj = s.gc_objs[idx];
        let ty = eng_subtype(eng,m.index,obj.type_idx);
        let id = canonical_id(eng,m.index,obj.type_idx).index;
        if id > 0x1fffffff { return host_snapshot_error(); }
        binary::write_u32le(data,(id<<3)|(if obj.is_array { 2 } else { 0 }));
        binary::write_u32le(data,if obj.is_array { obj.fields_len as u32 } else { 0 });
        if obj.byte_handle != 0 {
            for j in byte_page_count(obj.fields_len) {
                let base = s.byte_pages[obj.fields_start+j];
                let left = obj.fields_len-j*BYTE_PAGE;
                let n = if left < BYTE_PAGE { left } else { BYTE_PAGE };
                if base < 0 { data.resize(data.len+n,0); }
                else { data.append(s.byte_data[base..base+n]); }
            }
        } else {
            for i in obj.fields_len {
                let field = eng.pool.fields[ty.start1+(if obj.is_array { 0 } else { i })];
                let width = field_width(field.storage);
                let v = s.gc_vals[obj.fields_start+i];
                data.resize(29+host_field_pos(data.len-29,width),0);
                if v.kind == wtype::ValKind.Ref {
                    let r = v.ref_val;
                    if r.kind == wtype::RefKind.Null { binary::write_u32le(data,0); }
                    else if r.kind == wtype::RefKind.I31 { binary::write_u32le(data,(r.idx<<1)|1); }
                    else {
                        let valid = gc_check(s,r);
                        if !wtype::err_is_ok(valid) || offsets[r.idx] < 0 { return host_snapshot_error(); }
                        binary::write_u32le(data,((offsets[r.idx]+64)/2) as u32);
                    }
                } else {
                    for k in width {
                        let word = if k < 8 { v.lo } else { v.hi };
                        data.push((word>>(8*(k&7))) as! u8);
                    }
                }
            }
        }
        data.resize(29+host_field_pos(data.len-29,8),0);
    }
    binary::write_u32le(data,cards.len as u32);
    for card in cards { binary::write_u16le(data,card); }
    // Empty patch lists, instances, memories, tables, standalone
    // globals, host functions, weak references and extern arena.
    data.resize(data.len+72,0);
    binary::write_u32le(data,ids.len as u32);
    for idx in ids {
        data.push(1);
        binary::write_u64le(data,offsets[idx] as u64);
    }
    binary::write_u64le(data,0); // continuation slots and free list
    out.append(data);
    sha256(data,out);
    return wtype::err_ok();
}

fn host_object_index(items: const HostObject[:], at: i64) -> i64 {
    var lo: i64 = 0;
    var hi = items.len;
    while lo < hi {
        let mid = (lo+hi)/2;
        if items[mid].at < at { lo = mid+1; } else { hi = mid; }
    }
    if lo < items.len && items[lo].at == at { return lo; }
    return -1;
}

// Resolve and type-check every edge before allocating anything in the
// destination. Object indices may go forward and graphs may have cycles.
fn restore_host_roots(eng: const Engine&, m: ModuleHandle, s: Store&, input: const u8[:],
                      roots: RootToken[>..]&) -> wtype::Error {
    if !host_snapshot_store(eng,m,s) || s.gc_objs.len != 0 || s.roots.len != 0 || roots.len != 0 ||
       input.len < 149 || input[..8] != "WTSN0001" || binary::u32le(input,8) != 3 ||
       binary::u32le(input,12) != 5 || input[16] != 1 { return host_snapshot_error(); }
    let body = input[..input.len-32];
    var hash: u8[>..] = [];
    sha256(body,hash);
    if input[body.len..] != hash { return host_snapshot_error(); }
    let size = binary::u32le(body,25) as i64;
    if size > body.len-117 || (size&7) != 0 || size > s.limits.max_gc_bytes { return host_snapshot_error(); }
    let heap = body[29..29+size];
    var local: i64[>..] = [];
    local.resize(eng.canonical_parents.len,-1);
    for i in eng.modules[m.index].subtypes_len { local[canonical_id(eng,m.index,i as u32).index] = i; }
    var items: HostObject[>..] = [];
    var cards: u16[>..] = [];
    var at: i64 = 0;
    var cost: i64 = 0;
    while at < size {
        let h = binary::u32le(heap,at);
        let id = h>>3;
        let length = binary::u32le(heap,at+4) as i64;
        if id >= local.len || local[id] < 0 { return host_snapshot_error(); }
        let idx = local[id] as u32;
        let ty = eng_subtype(eng,m.index,idx);
        let array = ty.comp_kind == wtype::CompositeKind.Array;
        let n = if array { length } else { ty.len1 };
        let width = host_object_size(eng,ty,n);
        if width == 0 || width > size-at || (h&7) != (if array { 2 } else { 0 }) ||
           (!array && length != 0) || (length as u64) > s.limits.max_table_elements { return host_snapshot_error(); }
        let packed = array && eng.pool.fields[ty.start1].storage.kind == wtype::StorageKind.I8;
        cost += GC_HEADER+(if packed { n } else { n*GC_FIELD });
        if cost > s.limits.max_gc_bytes || items.len >= s.limits.max_store_objects ||
           (items.len as u64) >= s.limits.max_table_elements { return host_snapshot_error(); }
        items.push(HostObject { at,idx,n,array,packed });
        host_card(cards,at);
        at += width;
    }
    var p = 29+size;
    if binary::u32le(body,p) != cards.len || 2*cards.len > body.len-p-88 { return host_snapshot_error(); }
    p += 4;
    for card in cards {
        if card != binary::u16le(body,p) { return host_snapshot_error(); }
        p += 2;
    }
    for i in 72 { if body[p+i] != 0 { return host_snapshot_error(); } }
    let count = binary::u32le(body,p+72) as i64;
    p += 76;
    if count > s.limits.max_gc_mark_work || p+9*count+8 != body.len ||
       binary::u64le(body,body.len-8) != 0 || (count as u64) > 0xffffffffffffffff-s.root_serial {
        return host_snapshot_error();
    }
    var selected: i64[>..] = [];
    for i in count {
        let off = binary::u64le(body,p+1);
        if body[p] != 1 || off >= (size as u64) { return host_snapshot_error(); }
        let j = host_object_index(items,off as i64);
        if j < 0 { return host_snapshot_error(); }
        selected.push(j);
        p += 9;
    }
    var values: wtype::Value[>..] = [];
    for obj in items {
        if obj.bytes { continue; }
        let ty = eng_subtype(eng,m.index,obj.type_idx);
        var pos = obj.at+8;
        for i in obj.count {
            let st = eng.pool.fields[ty.start1+(if obj.array { 0 } else { i })].storage;
            let width = field_width(st);
            pos = host_field_pos(pos,width);
            let vt = wtype::storage_unpacked(st);
            var value = wtype::Value { kind: vt.kind, .. };
            if vt.kind == wtype::ValKind.Ref {
                let word = binary::u32le(heap,pos);
                value.ref_val = wtype::ref_null(vt.ref_type.heap);
                if (word&1) != 0 { value.ref_val = wtype::ref_i31(word>>1); }
                else if word != 0 {
                    let target = host_object_index(items,2*(word as i64)-64);
                    if target < 0 { return host_snapshot_error(); }
                    value.lo = (target+1) as u64;
                }
            } else {
                for k in width {
                    let byte = heap[pos+k] as u64;
                    if k < 8 { value.lo |= byte<<(8*k); }
                    else { value.hi |= byte<<(8*(k-8)); }
                }
            }
            values.push(value);
            pos += width;
        }
    }
    var objects: wtype::RefVal[>..] = [];
    var start: i64 = 0;
    for obj in items {
        let end = if obj.bytes { start } else { start+obj.count };
        let r,e = gc_allocate(s,m.index,obj.type_idx,obj.array,values[start..end],false,wtype::RefVal {});
        if !wtype::err_is_ok(e) { return e; }
        objects.push(r);
        start = end;
        if obj.bytes {
            let handle = byte_register(s,r.idx,false);
            let first = s.byte_pages.len;
            s.gc_objs[r.idx].byte_handle = handle;
            s.gc_objs[r.idx].fields_start = first;
            s.gc_objs[r.idx].fields_len = obj.count;
            s.gc_bytes += obj.count;
            s.byte_pages.resize(first+byte_page_count(obj.count),-1);
            for j in byte_page_count(obj.count) {
                let dst = byte_page(s,first+j);
                let left = obj.count-j*BYTE_PAGE;
                let n = if left < BYTE_PAGE { left } else { BYTE_PAGE };
                let src = obj.at+8+j*BYTE_PAGE;
                s.byte_data[dst..dst+n].move_from(heap[src..src+n]);
            }
        }
    }
    // Packed bytes have their own arena. Values were appended in wire
    // order, so this pass can replace the temporary one-based indices.
    for v,i in values {
        if v.kind == wtype::ValKind.Ref && v.lo != 0 { s.gc_vals[i] = wtype::val_ref(objects[v.lo-1]); }
    }
    s.gc_promoted = s.gc_order.len;
    for j in selected {
        let token,e = gc_root(s,objects[j]);
        if !wtype::err_is_ok(e) { return e; }
        roots.push(token);
    }
    return wtype::err_ok();
}
