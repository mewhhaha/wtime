namespace wrt;

import std;
import types.types;
import types.error;
import runtime.store;

// Packed byte arrays have no outgoing GC references. The page directory
// records -1 for untouched zero pages. Materialized pages can be recycled
// without writing a full Value for every byte in a large array.
let BYTE_PAGE: i64 = 4096;
let BYTE_YOUNG: u32 = 0x80000000;

fn byte_page_count(n: i64) -> i64 { (n+BYTE_PAGE-1)/BYTE_PAGE }

fn byte_register(s: Store&, idx: u32, nursery: bool) -> u32 {
    if nursery {
        s.byte_young.push(idx);
        return BYTE_YOUNG | ((s.byte_young.len as u32)<<1);
    }
    var slot = s.byte_old.len as u32;
    if s.byte_old_free.len > 0 {
        slot = s.byte_old_free.pop();
        s.byte_old[slot] = idx;
    } else { s.byte_old.push(idx); }
    return (slot+1)<<1;
}

// Raw slots are valid only until the next collection in this Store.
// RootToken and RefVal remain the checked interfaces across collections.
fn byte_from_raw(s: const Store&, raw: u32) -> wtype::RefVal,wtype::Error {
    let nursery = (raw & BYTE_YOUNG) != 0;
    let slot = (((raw & ~BYTE_YOUNG)>>1) as i64)-1;
    if slot >= 0 && slot < (if nursery { s.byte_young.len } else { s.byte_old.len }) {
        let idx = if nursery { s.byte_young[slot] } else { s.byte_old[slot] };
        if idx < s.gc_objs.len {
            let obj = s.gc_objs[idx];
            if obj.alive && obj.byte_handle == raw {
                return wtype::RefVal { kind: wtype::RefKind.Array, heap: wtype::heap_defined(obj.type_idx),
                    idx: idx, gen: obj.gen, owner: s.store_id, .. },wtype::err_ok();
            }
        }
    }
    return wtype::RefVal {},wtype::err_new(wtype::ErrorKind.Host,"invalid raw byte array");
}

fn byte_release(s: Store&, obj: GcObjRec) {
    for j in byte_page_count(obj.fields_len) {
        let base = s.byte_pages[obj.fields_start+j];
        if base >= 0 { s.byte_free.push(base); }
    }
    if (obj.byte_handle & BYTE_YOUNG) == 0 {
        let slot = (obj.byte_handle>>1)-1;
        s.byte_old[slot] = 0xffffffff;
        s.byte_old_free.push(slot);
    }
}

fn byte_page(s: Store&, pos: i64) -> i64 {
    let base = s.byte_pages[pos];
    if base >= 0 { return base; }
    var offset = s.byte_data.len;
    if s.byte_free.len > 0 {
        offset = s.byte_free.pop();
        fill_span(s.byte_data[offset..offset+BYTE_PAGE],0);
    } else { s.byte_data.resize(offset+BYTE_PAGE,0); }
    s.byte_pages[pos] = offset;
    return offset;
}

fn reclaim_inactive_gc_space(s: Store&) {
    if s.byte_free.len == 0 { return; }
    // Move materialized pages down in address order and repair each
    // directory entry. No rooted object or raw slot changes identity.
    var owner: i64[>..] = [];
    owner.resize(s.byte_data.len/BYTE_PAGE,-1);
    for base,i in s.byte_pages {
        if base >= 0 { owner[base/BYTE_PAGE] = i; }
    }
    var next: i64 = 0;
    for pos,i in owner {
        if pos < 0 { continue; }
        let base = i*BYTE_PAGE;
        if base != next {
            s.byte_data[next..next+BYTE_PAGE].move_from(s.byte_data[base..base+BYTE_PAGE]);
            s.byte_pages[pos] = next;
        }
        next += BYTE_PAGE;
    }
    s.byte_data.resize(next,0);
    s.byte_free.clear();
}

fn array_read(s: const Store&, obj: GcObjRec, i: i64) -> wtype::Value {
    if obj.byte_handle == 0 { return s.gc_vals[obj.fields_start+i]; }
    let base = s.byte_pages[obj.fields_start+i/BYTE_PAGE];
    if base < 0 { return wtype::val_u32(0); }
    return wtype::val_u32(s.byte_data[base+i%BYTE_PAGE]);
}

fn array_write(s: Store&, obj: GcObjRec, i: i64, v: wtype::Value) {
    if obj.byte_handle == 0 { s.gc_vals[obj.fields_start+i] = v; return; }
    let pos = obj.fields_start+i/BYTE_PAGE;
    let b = v.lo as! u8;
    if b == 0 && s.byte_pages[pos] < 0 { return; }
    let base = byte_page(s,pos);
    s.byte_data[base+i%BYTE_PAGE] = b;
}
