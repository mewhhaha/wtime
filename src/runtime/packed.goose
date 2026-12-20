namespace wrt;

import std;
import types.types;
import types.error;
import runtime.store;

// Packed byte arrays have no outgoing GC references. The page directory
// records -1 for untouched zero pages. Materialized pages can be recycled
// without writing a full Value for every byte in a large array.
let BYTE_PAGE: i64 = 4096;
// Host handles are even. Guest arrays use the page directory directly,
// without consuming host slots or changing the guest's GC accounting.
let BYTE_GUEST: u32 = 1;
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
    if obj.byte_handle != BYTE_GUEST && (obj.byte_handle & BYTE_YOUNG) == 0 {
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

// A zero write into an absent page should not materialize it.
fn byte_write_slice(s: Store&, obj: GcObjRec, off: i64, data: const u8[:]) {
    var i: i64 = 0;
    while i < data.len {
        let page = obj.fields_start+(off+i)/BYTE_PAGE;
        let pos = (off+i)%BYTE_PAGE;
        let n = min(data.len-i,BYTE_PAGE-pos);
        var k: i64 = 0;
        if s.byte_pages[page] < 0 {
            while k < n && data[i+k] == 0 { k += 1; }
        }
        if k != n {
            let at = byte_page(s,page)+pos;
            s.byte_data[at..at+n].move_from(data[i..i+n]);
        }
        i += n;
    }
}

// Split each transfer at both page boundaries. Keep offsets across page
// allocation because growing byte_data can move the backing buffer.
fn copy_bytes_paged(s: Store&, x: GcObjRec, from: i64, y: GcObjRec, to: i64, n: i64) {
    var lo: i64 = 0;
    var hi = n;
    while lo < hi {
        var start = lo;
        var end = hi;
        if to > from {
            let room = 1+min((from+hi-1)%BYTE_PAGE,(to+hi-1)%BYTE_PAGE);
            start = max(lo,hi-room);
            hi = start;
        } else {
            let room = BYTE_PAGE-max((from+lo)%BYTE_PAGE,(to+lo)%BYTE_PAGE);
            end = min(hi,lo+room);
            lo = end;
        }
        let base = s.byte_pages[x.fields_start+(from+start)/BYTE_PAGE];
        let size = end-start;
        if base < 0 { fill_bytes(s,y,to+start,size,0); }
        else {
            let src = base+(from+start)%BYTE_PAGE;
            let dst = byte_page(s,y.fields_start+(to+start)/BYTE_PAGE)+(to+start)%BYTE_PAGE;
            s.byte_data[dst..dst+size].move_from(s.byte_data[src..src+size]);
        }
    }
}

fn fill_bytes(s: Store&, obj: GcObjRec, off: i64, n: i64, value: u8) {
    var i = off;
    while i < off+n {
        let page = obj.fields_start+i/BYTE_PAGE;
        let pos = i%BYTE_PAGE;
        let size = min(off+n-i,BYTE_PAGE-pos);
        if value != 0 || s.byte_pages[page] >= 0 {
            let at = byte_page(s,page)+pos;
            fill_span(s.byte_data[at..at+size],value);
        }
        i += size;
    }
}
