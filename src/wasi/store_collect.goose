namespace wwasi;

import std;
import binary;
import types.types;
import decode.module;
import aot.store_metadata;
import aot.store_layout;
import aot.store_elf;
import wasi.native;
import wasi.store_cont;

// Every frame in a linked Store shares a compressed pointer window.
// Index layouts by Store-wide canonical ID, and return PCs by image.
struct HeapLayout {
    size: i64 = 0, // struct size or array element width
    array: bool = false,
    start: i64 = 0,
    count: i64 = 0,
}

struct RootRange {
    at: i64,
    count: i64,
    table: bool,
}

struct TraceImage {
    first: u64,
    last: u64,
    start: i64,
    end: i64,
    state: i64,
}

struct NativeTrace {
    layouts: HeapLayout[>..]&,
    tags: HeapLayout[>..]&,
    fields: u32[>..]&,
    roots: RootRange[>..]&,
    images: TraceImage[>..]&,
    maps: u8[>..]&,
}

fn trace_register(t: NativeTrace&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    code: const waot::StoreCode&, ids: const u32[:], begin: i64, tables: i64, elements: i64) {
    let start = t.maps.len;
    t.maps.append(code.maps);
    t.images.push(TraceImage { code.first,code.last,start,t.maps.len,begin });
    for ty,i in m.subtypes {
        if ty.comp_kind != wtype::CompositeKind.Struct && ty.comp_kind != wtype::CompositeKind.Array { continue; }
        let id = ids[i] as i64;
        if id >= t.layouts.len { t.layouts.resize(id+1,HeapLayout {}); }
        if t.layouts[id].size != 0 { continue; }
        let first = t.fields.len;
        let array = ty.comp_kind == wtype::CompositeKind.Array;
        var pos: u32 = 8;
        if ty.has_descriptor { t.fields.push(pos); pos += 4; }
        for j in ty.start1..ty.start1+ty.len1 {
            let storage = m.fields[j].storage;
            let width = waot::gc_width(m,storage) as u32;
            pos = waot::gc_field_offset(pos,width);
            if waot::gc_compressed(m,storage) { t.fields.push(pos); }
            pos += width;
        }
        let size = if array { pos-8 } else { (pos+7)&0xfffffff8 };
        t.layouts[id] = HeapLayout { size as i64,array,first,t.fields.len-first };
    }
    // Only definitions consume tag IDs. Imports alias the original tag.
    for tag in m.tags {
        let ty = m.subtypes[tag.function];
        var offsets: i32[>..] = [];
        let size = waot::store_payload(m,ty,offsets);
        let first = t.fields.len;
        for i in ty.len1 {
            if m.val_types[ty.start1+i].kind == wtype::ValKind.Ref { t.fields.push(offsets[i] as u32); }
        }
        t.tags.push(HeapLayout { size,false,first,t.fields.len-first });
    }
    for g,i in m.globals {
        if g.ty.value.kind == wtype::ValKind.Ref {
            let off = meta.global_offsets[m.imported_globals+i] as i64;
            if off != 0xffffffff { t.roots.push(RootRange { begin+CTX+off,1,false }); }
        }
    }
    var at = begin+tables+8*(m.imported_tables+m.tables.len);
    for cap in meta.table_caps {
        t.roots.push(RootRange { at+24,cap as i64,true });
        at += 24+8*(cap as i64);
    }
    // Passive managed segments contain only reference words and padding.
    if meta.elem_bytes > 0 { t.roots.push(RootRange { begin+elements,(meta.elem_bytes/8) as i64,false }); }
}

fn trace_index(data: const u8[:], at: i64, n: i64, stride: i64, key: u32) -> i64 {
    var lo: i64 = 0;
    var hi = n;
    while lo < hi {
        let mid = (lo+hi)/2;
        let value = binary::u32le(data,at+mid*stride);
        if key == value { return mid; }
        if key < value { hi = mid; }
        else { lo = mid+1; }
    }
    return -1;
}

// The descriptor reader has bounded the entry directory and slot data.
// Rust chooses the smallest of wide and compact encodings for each image.
fn trace_frame(data: const u8[:], pc: u32, cur: i64, stop: i64,
    saved: i64[:], slots: i64[>..]&) -> i64 {
    if data.len < 16 { return -1; }
    let entries = binary::u32le(data,0) as i64;
    let encoding = binary::u32le(data,4);
    let at = binary::u32le(data,8) as i64;
    let roots = binary::u32le(data,12) as i64;
    let wide = encoding == 0 || encoding == 3;
    let stride: i64 = if wide { 16 } else { 12 };
    let idx = trace_index(data,at,entries,stride,pc);
    if idx < 0 { return -1; }
    let entry = at+stride*idx;
    var pos: i64 = 0;
    var frame: i64 = 0;
    var n: i64 = 0;
    var pushed: i64 = 0;
    var live: i64 = 0;
    if wide {
        frame = binary::u32le(data,entry+4) as i64;
        pos = roots+4*(binary::u32le(data,entry+8) as i64);
        n = binary::u32le(data,entry+12) as i64;
        if encoding == 3 {
            pushed = n>>27;
            live = (n>>22)&31;
            n &= 0x3fffff;
        }
    } else {
        pos = roots+4+(binary::u32le(data,entry+4) as i64);
        frame = binary::u16le(data,entry+8) as i64;
        n = binary::u16le(data,entry+10) as i64;
        if encoding != 1 {
            pushed = frame>>11;
            live = n>>11;
            frame &= 2047;
            n &= 2047;
        }
        if encoding == 4 {
            // V3 stores unusual frame sizes and slot counts out of line.
            let frames = binary::u32le(data,20) as i64;
            let counts = binary::u32le(data,24) as i64;
            let frame_at = at+stride*entries;
            let count_at = frame_at+8*frames;
            if roots != count_at+8*counts { return -1; }
            if frame == 2047 {
                let k = trace_index(data,frame_at,frames,8,idx as u32);
                if k < 0 { return -1; }
                frame = binary::u32le(data,frame_at+8*k+4) as i64;
            } else { frame = 8+16*frame; }
            if n == 2047 {
                let k = trace_index(data,count_at,counts,8,idx as u32);
                if k < 0 { return -1; }
                n = binary::u32le(data,count_at+8*k+4) as i64;
            }
        } else { frame *= 8; }
    }
    let caller = cur+8+frame;
    if caller > stop || pos+n > data.len { return -1; }
    var delta: i64 = 0;
    for i in n {
        if pos >= data.len { return -1; }
        let b: u8 = if wide { 255 } else { data[pos] };
        if !wide { pos += 1; }
        if b == 255 {
            if pos+4 > data.len { return -1; }
            delta = binary::u32le(data,pos) as! i32;
            pos += 4;
        } else { delta += 8*(b as i64); }
        slots.push(cur+8+delta);
    }
    var save = caller;
    for i in 5 {
        let bit: i64 = 1<<i;
        if (live&bit) != 0 { slots.push(saved[i]); }
        if (pushed&bit) != 0 { save -= 8; saved[i] = save; }
    }
    return caller;
}

fn trace_stack(t: NativeTrace&, frames: const u8[:], base: u64, sp: u64, end: u64, slots: i64[>..]&) -> bool {
    if sp < base+40 || end <= sp || end-base > (frames.len as u64) { return false; }
    var cur = (sp-base) as i64;
    let stop = (end-base) as i64;
    var saved: i64[5] = [0;5];
    for i in 5 { saved[i] = cur-8*(i+1); }
    while cur < stop {
        if stop-cur < 8 { return false; }
        let pc = binary::u64le(frames,cur);
        var next: i64 = -1;
        for img in t.images {
            if pc >= img.first && pc < img.last {
                next = trace_frame(t.maps[img.start..img.end],(pc-img.first) as u32,cur,stop,saved,slots);
                break;
            }
        }
        if next <= cur { return false; }
        cur = next;
    }
    return true;
}

// Stage the compacted heap and root updates separately. A failed walk
// leaves the old heap, saved registers and instance cells untouched.
root struct Evacuation {
    base: u64 = 0,
    limit: u64 = 0,
    moved: u32[>..] = [],
    live: u8[>..] = [],
    slots: i64[>..] = [],
    values: u64[>..] = [],
    payloads: u64[>..] = [],
    updates: u64[>..] = [],
}

fn heap_copy(data: u8[:], address: u64, write: i64) -> bool {
    var at: i64 = 0;
    while at < data.len {
        let end = if data.len-at > 65536 { at+65536 } else { data.len };
        if native_store_sync_page(data[at..end],(address as i64)+at,write) != 0 { return false; }
        at = end;
    }
    return true;
}

fn heap_size(t: NativeTrace&, header: u32, length: u32) -> i64 {
    let kind = header&7;
    if kind == 4 { return 16; } // boxed external handle
    let id = (header>>3) as i64;
    if id >= t.layouts.len || t.layouts[id].size == 0 { return 0; }
    let ty = t.layouts[id];
    if kind == 2 && ty.array { return (15+ty.size*(length as i64))& -8; }
    if kind == 0 && !ty.array { return ty.size; }
    return 0;
}

fn evacuate(t: NativeTrace&, e: Evacuation&, old: u64) -> u64 {
    // Includes null, tagged i31 and extern immediates, and references
    // owned by other arenas (functions, continuations and exceptions).
    if old < e.base || old >= e.limit || (old&3) != 0 { return old; }
    if (old&7) != 0 { return 0; }
    let index = ((old-e.base)>>3) as i64;
    let prev = e.moved[index];
    if prev != 0 { return e.base+(prev as u64)-1; }
    var header: u8[8] = [0;8];
    if native_store_sync_page(header,old as i64,0) != 0 { return 0; }
    let n = heap_size(t,binary::u32le(header,0),binary::u32le(header,4));
    let at = e.live.len;
    if n <= 0 || (n as u64) > e.limit-old || ((at+n) as u64) > e.limit-e.base { return 0; }
    e.live.resize(at+n,0);
    if !heap_copy(e.live[at..],old,0) { return 0; }
    e.moved[index] = (at+1) as u32;
    return e.base+(at as u64);
}

// Cheney scan. Newly discovered objects extend the work queue in place.
// Never hold a slice into the queue across an evacuation.
fn trace_objects(t: NativeTrace&, e: Evacuation&) -> bool {
    var scan: i64 = 0;
    while scan < e.live.len {
        let header = binary::u32le(e.live,scan);
        let length = binary::u32le(e.live,scan+4);
        let size = heap_size(t,header,length);
        if size <= 0 || size > e.live.len-scan { return false; }
        if (header&7) != 4 {
            let layout = t.layouts[header>>3];
            let n = if layout.array && layout.count != 0 { length as i64 } else { layout.count };
            for i in n {
                let off = if layout.array { 8+4*i } else { t.fields[layout.start+i] as i64 };
                let at = scan+off;
                let word = binary::u32le(e.live,at);
                if word == 0 || (word&3) != 0 { continue; }
                let old = (e.base&0xfffffffe00000000)+((word as u64)<<1);
                let ptr = evacuate(t,e,old);
                if ptr == 0 { return false; }
                for j in 4 { e.live[at+j] = (ptr>>(1+8*j)) as! u8; }
            }
        }
        scan += size;
    }
    return true;
}

// Exception records have stable native addresses. A rethrow can reach
// their payload even after the active exception pointer has been cleared.
fn trace_exceptions(t: NativeTrace&, e: Evacuation&, head: u64) -> bool {
    var page = head;
    var buffer: u8[>..] = [];
    buffer.resize(65536,0);
    while page != 0 {
        if !heap_copy(buffer,page,0) { return false; }
        let limit = binary::u64le(buffer,8);
        if limit < page+16 || limit > page+65536 { return false; }
        let end = (limit-page) as i64;
        var pos: i64 = 16;
        while pos < end {
            let tag = binary::u32le(buffer,pos);
            if tag >= t.tags.len { return false; }
            let layout = t.tags[tag];
            if layout.size < 16 || layout.size > end-pos { return false; }
            for i in layout.count {
                let at = pos+(t.fields[layout.start+i] as i64);
                let old = binary::u64le(buffer,at);
                let ptr = evacuate(t,e,old);
                if ptr == 0 && old != 0 { return false; }
                if ptr != old {
                    e.payloads.push(page+(at as u64));
                    e.updates.push(ptr);
                }
            }
            pos += layout.size;
        }
        page = binary::u64le(buffer,0);
    }
    return true;
}

fn trace_roots(t: NativeTrace&, frames: const u8[:], begin: i64, e: Evacuation&) -> bool {
    let base = binary::u64le(frames,begin+304)-((begin+CTX) as u64);
    if !trace_stack(t,frames,base,binary::u64le(frames,begin+272),binary::u64le(frames,begin+64),e.slots) { return false; }
    for img in t.images {
        let f = img.state;
        let head = binary::u64le(frames,f+464);
        if head != 0 && !trace_exceptions(t,e,head) { return false; }
        var node = binary::u64le(frames,f+72);
        var remaining = frames.len/24;
        while node != 0 {
            if remaining == 0 || node < base || node-base > ((frames.len-24) as u64) { return false; }
            remaining -= 1;
            let at = (node-base) as i64;
            let stop = binary::u64le(frames,at+8);
            let sp = binary::u64le(frames,at+16);
            if sp != 0 && stop != 0 && !trace_stack(t,frames,base,sp,stop,e.slots) { return false; }
            node = binary::u64le(frames,at);
        }
        let init = binary::u64le(frames,f+80);
        let count = binary::u64le(frames,f+88);
        if count != 0 {
            if init < base || init-base > (frames.len as u64) || count > ((frames.len as u64)-(init-base))/8 { return false; }
            for i in count as i64 { e.slots.push(((init-base) as i64)+8*i); }
        }
    }
    for r in t.roots {
        let n = if r.table { binary::u32le(frames,r.at-16) as i64 } else { r.count };
        if n > r.count || !binary::range_ok(frames,r.at,8*n) { return false; }
        for i in n {
            let at = r.at+8*i;
            let value = binary::u64le(frames,at);
            if value >= e.base && value < e.limit { e.slots.push(at); }
        }
    }
    for at in e.slots {
        if !binary::range_ok(frames,at,8) { return false; }
        let old = binary::u64le(frames,at);
        let ptr = evacuate(t,e,old);
        if ptr == 0 && old != 0 { return false; }
        e.values.push(ptr);
    }
    return true;
}

fn collect_native(t: NativeTrace&, frames: u8[:], begin: i64, capacity: i64) -> u64 {
    let limit = binary::u64le(frames,begin+8);
    let cursor = binary::u64le(frames,begin);
    let requested = binary::u64le(frames,begin+264);
    if limit <= (capacity as u64) || requested > (capacity as u64) { return 12; }
    let base = limit-(capacity as u64);
    if cursor < base || cursor > limit || (cursor&7) != 0 { return 12; }
    var e = Evacuation { base: base,limit: cursor, .. };
    e.moved.resize(((cursor-base)/8) as i64,0);
    if !trace_roots(t,frames,begin,e) || !trace_objects(t,e) { return 12; }
    let next = base+(e.live.len as u64);
    if requested > limit-next || !heap_copy(e.live,base,1) { return 12; }
    for at,i in e.slots { put64(frames,at,e.values[i]); }
    var word: u8[8] = [0;8];
    for address,i in e.payloads {
        put64(word,0,e.updates[i]);
        let _ = native_store_sync_page(word,address as i64,1);
    }
    put64(frames,begin,next);
    put64(frames,begin+56,binary::u64le(frames,begin+56)+1);
    return 0;
}
