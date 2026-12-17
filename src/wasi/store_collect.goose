namespace wwasi;

import std;
import binary;
import types.types;
import decode.module;
import aot.store_metadata;
import aot.store_layout;
import aot.store_elf;
import wasi.native;
import wasi.store_target;
import aot.serialized;
import wasi.store_cont;

// Every frame in a linked Store shares a compressed pointer window.
// Index layouts by Store-wide canonical ID, and return PCs by image.
struct HeapLayout {
    size: i64 = 0, // struct size or array element width
    array: bool = false,
    weak_eligible: bool = false,
    start: i64 = 0,
    count: i64 = 0,
}

struct RootRange {
    at: i64,
    count: i64,
    table: bool,
    dropped: i64,
}

struct TraceImage {
    first: u64,
    last: u64,
    start: i64,
    end: i64,
    state: i64,
}

// Weak edges hold the old addresses until compaction commits. A zero
// value represents a weak reference to the key itself. A registered
// array uses the owner slot for its identity and leaves the key zero.
struct NativeWeakEdge {
    id: u64 = 0,
    owner: u64 = 0,
    key: u64 = 0,
    value: u64 = 0,
}

struct NativeCallers {
    addresses: u64[64] = [0;64],
    len: i64 = 0,
}

struct NativeTrace {
    layouts: HeapLayout[>..]&,
    tags: HeapLayout[>..]&,
    fields: u32[>..]&,
    roots: RootRange[>..]&,
    images: TraceImage[>..]&,
    maps: u8[>..]&,
    pins: u64[>..]&,
    weak: NativeWeakEdge[>..]&?,
    callers: NativeCallers&?,
}

// Field offsets are at most the size of the managed heap. A continuation
// field carries an uncompressed handle rather than a compressed pointer.
let CONT_FIELD: u32 = 0x80000000;

fn trace_tag(t: NativeTrace&, m: const wdec::Module&, ty: wtype::SubTypeRec) {
    var offsets: i32[>..] = [];
    let size = waot::store_payload(m,ty,offsets);
    let first = t.fields.len;
    for i in ty.len1 {
        if m.val_types[ty.start1+i].kind == wtype::ValKind.Ref { t.fields.push(offsets[i] as u32); }
    }
    t.tags.push(HeapLayout { size,false,false,first,t.fields.len-first });
}

fn trace_register(t: NativeTrace&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    code: const waot::StoreCode&, ids: const u32[:], begin: i64, tables: i64, elements: i64) {
    // Only definitions consume tag IDs. Imports alias the original tag.
    for tag in m.tags { trace_tag(t,m,m.subtypes[tag.function]); }
    trace_register_frame(t,m,meta,code,ids,begin,tables,elements);
}

fn trace_register_image(t: NativeTrace&, code: const waot::StoreCode&, begin: i64) {
    let start = t.maps.len;
    t.maps.append(code.maps);
    t.images.push(TraceImage { code.first,code.last,start,t.maps.len,begin });
}

fn trace_register_frame(t: NativeTrace&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    code: const waot::StoreCode&, ids: const u32[:], begin: i64, tables: i64, elements: i64) {
    trace_register_image(t,code,begin);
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
            else if storage.kind == wtype::StorageKind.Val && storage.val_type.kind == wtype::ValKind.Ref &&
                waot::store_cont_ref(m,storage.val_type.ref_type.heap) { t.fields.push(pos|CONT_FIELD); }
            pos += width;
        }
        let size = if array { pos-8 } else { (pos+7)&0xfffffff8 };
        let weak = array && size == 4 && t.fields.len == first+1 &&
            m.fields[ty.start1].mutable && m.fields[ty.start1].storage.val_type.ref_type.nullable;
        t.layouts[id] = HeapLayout { size as i64,array,weak,first,t.fields.len-first };
    }
    for g,i in m.globals {
        if g.ty.value.kind == wtype::ValKind.Ref {
            let off = meta.global_offsets[m.imported_globals+i] as i64;
            if off != 0xffffffff { t.roots.push(RootRange { begin+CTX+off,1,false,-1 }); }
        }
    }
    var at = begin+tables+8*(m.imported_tables+m.tables.len);
    for cap in meta.table_caps {
        t.roots.push(RootRange { at+24,cap as i64,true,-1 });
        at += 24+8*(cap as i64);
    }
    // elem.drop makes a segment inaccessible without clearing its words.
    // The drop byte belongs to the defining instance's context.
    for r in meta.passive {
        let flag = if meta.dropped < 0 { -1 } else { begin+CTX+meta.dropped+(r.segment as i64) };
        t.roots.push(RootRange { begin+elements+(r.start as i64),r.count as i64,false,flag });
    }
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
    // AArch64 stores FP between LR and the packed X19..X23 saves.
    // The mask can change at each frame, including across module calls.
    var save = caller-root_save_gap();
    for i in 5 {
        let bit: i64 = 1<<i;
        if (live&bit) != 0 { slots.push(saved[i]); }
        if (pushed&bit) != 0 { save -= 8; saved[i] = save; }
    }
    return caller;
}

fn root_save_gap() -> i64 {
    return if waot::store_arch(STORE_TARGET) == "aarch64" { 8 } else { 0 };
}

fn trace_stack(t: NativeTrace&, frames: const u8[:], base: u64, sp: u64, end: u64, slots: i64[>..]&) -> bool {
    if sp < base+40+(root_save_gap() as u64) || end <= sp || end-base > (frames.len as u64) { return false; }
    var cur = (sp-base) as i64;
    let stop = (end-base) as i64;
    var saved: i64[5] = [0;5];
    for i in 5 { saved[i] = cur-root_save_gap()-8*(i+1); }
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
    scratch: u64 = 0,
    forwarding: u64 = 0,
    chunk: u8[>..] = [],
    live_len: i64 = 0,
    registered: dictionary<u64,bool> = dictionary<u64,bool> {},
    tables: i64[>..] = [],
    next_table: i64 = 0,
    pairs: i64[>..] = [],
    waiting: u32[>..] = [],
    ready: u32[>..<] = [],
    live: u8[>..] = [],
    slots: i64[>..] = [],
    values: u64[>..] = [],
    bound_slots: i64[>..] = [],
    bound_values: u64[>..] = [],
    payloads: u64[>..] = [],
    updates: u64[>..] = [],
    pins: u64[>..] = [],
    sweep: bool = false,
    keys: u64[>..] = [],
    marked: bool[>..] = [],
    work: i64[>..] = [],
}

fn trace_handle(e: Evacuation&, key: u64) {
    let slot = (key&0xffffffff) as i64 - 1;
    if slot < 0 || slot >= e.keys.len || e.keys[slot] != key || e.marked[slot] { return; }
    e.marked[slot] = true;
    e.work.push(slot);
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

// Keep large temporary copies outside Goose's per-array regions. The
// native mapping is private and zero-filled, so untouched forwarding
// entries for the interiors of large arrays never need physical pages.
fn moved_slot(e: const Evacuation&, index: i64) -> u32 {
    if e.scratch == 0 { return e.moved[index]; }
    var data: u8[4] = [0;4];
    let _ = native_store_sync_page(data,(e.forwarding as i64)+4*index,0);
    return binary::u32le(data,0);
}

fn set_moved_slot(e: Evacuation&, index: i64, v: u32) {
    if e.scratch == 0 { e.moved[index] = v; return; }
    var data: u8[4] = [0;4];
    for j in 4 { data[j] = (v>>(8*j)) as! u8; }
    let _ = native_store_sync_page(data,(e.forwarding as i64)+4*index,1);
}

fn copy_heap_range(chunk: u8[:], to: u64, from: u64, length: i64) -> bool {
    var pos: i64 = 0;
    while pos < length {
        let n = if length-pos < chunk.len { length-pos } else { chunk.len };
        if native_store_sync_page(chunk[..n],(from as i64)+pos,0) != 0 ||
            native_store_sync_page(chunk[..n],(to as i64)+pos,1) != 0 { return false; }
        pos += n;
    }
    return true;
}

fn staged_word(e: const Evacuation&, at: i64, wide: bool) -> u64 {
    if e.scratch == 0 {
        if wide { return binary::u64le(e.live,at); }
        return binary::u32le(e.live,at) as u64;
    }
    var data: u8[8] = [0;8];
    let n: i64 = if wide { 8 } else { 4 };
    let _ = native_store_sync_page(data[..n],(e.scratch as i64)+at,0);
    return binary::u64le(data,0);
}

// Eight-byte slot index plus one fits in 29 bits. The high
// bit instead identifies a list of ephemerons waiting for that object.
// An edge can wait for its owner once and then for its key once.
let GC_WAIT: u32 = 0x80000000;

fn relocated(e: const Evacuation&, ptr: u64) -> u64 {
    if ptr < e.base || ptr >= e.limit || (ptr&7) != 0 { return 0; }
    let off = moved_slot(e,((ptr-e.base)>>3) as i64);
    if off == 0 || off >= GC_WAIT { return 0; }
    return e.base+(((off as u64)-1)<<3);
}

fn evacuate(t: NativeTrace&, e: Evacuation&, old: u64) -> u64 {
    if e.sweep { trace_handle(e,old); }
    // Includes null, tagged i31 and extern immediates, and references
    // owned by other arenas (functions, continuations and exceptions).
    if old < e.base || old >= e.limit || (old&3) != 0 { return old; }
    if (old&7) != 0 { return 0; }
    let index = ((old-e.base)>>3) as i64;
    let prev = moved_slot(e,index);
    if prev != 0 && prev < GC_WAIT { return e.base+(((prev as u64)-1)<<3); }
    var header: u8[8] = [0;8];
    if native_store_sync_page(header,old as i64,0) != 0 { return 0; }
    let n = heap_size(t,binary::u32le(header,0),binary::u32le(header,4));
    let at = e.live_len;
    if n <= 0 || (n as u64) > e.limit-old || ((at+n) as u64) > e.limit-e.base { return 0; }
    if e.scratch == 0 {
        e.live.resize(at+n,0);
        if !heap_copy(e.live[at..],old,0) { return 0; }
    } else if !copy_heap_range(e.chunk,e.scratch+(at as u64),old,n) { return 0; }
    if (header[0]&7) == 2 {
        let registered = e.registered.get(old);
        if registered { e.tables.push(at); }
    }
    e.live_len += n;
    set_moved_slot(e,index,((at>>3)+1) as u32);
    var link = prev;
    while link >= GC_WAIT {
        let slot = link-GC_WAIT;
        e.ready.push(slot);
        link = e.waiting[slot];
    }
    return e.base+(at as u64);
}

// Cheney scan. Newly discovered objects extend the work queue in place.
// Never hold a slice into the queue across an evacuation.
fn trace_objects(t: NativeTrace&, e: Evacuation&, scan: i64&) -> bool {
    while scan < e.live_len {
        let prefix = staged_word(e,scan,true);
        let header = prefix as! u32;
        let length = (prefix>>32) as u32;
        let size = heap_size(t,header,length);
        if size <= 0 || size > e.live_len-scan { return false; }
        // The copy queue is scanned in evacuation order. A table's
        // values become reachable only when their keys are marked.
        if e.next_table < e.tables.len && e.tables[e.next_table] == scan {
            e.next_table += 1;
            if (length&1) != 0 || !t.layouts[header>>3].weak_eligible { return false; }
            for i in (length as i64)/2 {
                let at = scan+8+i*8;
                if staged_word(e,at,true) == 0 { continue; }
                if e.waiting.len >= 0x7fffffff { return false; }
                e.pairs.push(at);
                e.ready.push(e.waiting.len as u32);
                e.waiting.push(0);
            }
        } else if (header&7) != 4 {
            let layout = t.layouts[header>>3];
            let n = if layout.array && layout.count != 0 { length as i64 } else { layout.count };
            for i in n {
                let field = t.fields[layout.start+(if layout.array { 0 } else { i })];
                let off = if layout.array { 8+layout.size*i } else { (field&0x7fffffff) as i64 };
                let at = scan+off;
                if (field&CONT_FIELD) != 0 {
                    if e.sweep { trace_handle(e,staged_word(e,at,true)); }
                    continue;
                }
                let word = staged_word(e,at,false);
                if word == 0 || (word&3) != 0 { continue; }
                let old = (e.base&0xfffffffe00000000)+((word as u64)<<1);
                let ptr = evacuate(t,e,old);
                if ptr == 0 { return false; }
                if e.scratch == 0 {
                    for j in 4 { e.live[at+j] = (ptr>>(1+8*j)) as! u8; }
                } else {
                    for j in 4 { e.chunk[j] = (ptr>>(1+8*j)) as! u8; }
                    if native_store_sync_page(e.chunk[..4],(e.scratch as i64)+at,1) != 0 { return false; }
                }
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

fn trace_chain(t: NativeTrace&, data: const u8[:], base: u64, head: u64, slots: i64[>..]&) -> bool {
    var node = head;
    var remaining = data.len/24;
    while node != 0 {
        if remaining == 0 || node < base || node-base > ((data.len-24) as u64) { return false; }
        remaining -= 1;
        let at = (node-base) as i64;
        let stop = binary::u64le(data,at+8);
        let sp = binary::u64le(data,at+16);
        if sp != 0 && stop != 0 && !trace_stack(t,data,base,sp,stop,slots) { return false; }
        node = binary::u64le(data,at);
    }
    return true;
}

// The root stack is part of the frame arena (a mirror for C callers).
// A child owns a separate mapping. Copy only its used range, including
// the stub's register saves, then stage writes to its native addresses.
fn trace_fiber(t: NativeTrace&, e: Evacuation&, frames: const u8[:], base: u64, stack: Fiber, sp: u64) -> bool {
    let stop = stack.state[0];
    let chain = stack.state[1];
    let low = stack.saved;
    if low < stack.floor || low >= stack.top || stop > stack.top { return false; }
    // A host import publishes the whole stack through its chain node.
    // The allocation and suspension stubs also have a direct PC slot.
    if sp == 0 && chain == 0 { return false; }
    if sp != 0 && sp < low+40+(root_save_gap() as u64) { return false; }
    if low >= base && stack.top-base <= (frames.len as u64) {
        return (sp == 0 || trace_stack(t,frames,base,sp,stop,e.slots)) && trace_chain(t,frames,base,chain,e.slots);
    }
    if stack.top-low > 0x7fffffffffffffff { return false; }
    var data: u8[>..] = [];
    data.resize((stack.top-low) as i64,0);
    var slots: i64[>..] = [];
    if !heap_copy(data,low,0) { return false; }
    if e.sweep {
        // Store maps describe managed pointers, but omit contref locals
        // and saves. Keep matching generation-checked keys conservatively.
        if sp < low || stop < sp { return false; }
        let start = if sp-low >= 64 { (sp-low) as i64 - 64 } else { 0 };
        var at = start;
        while at+8 <= (stop-low) as i64 {
            trace_handle(e,binary::u64le(data,at));
            at += 8;
        }
        if e.base == 0 { return true; }
    }
    if (sp != 0 && !trace_stack(t,data,low,sp,stop,slots)) || !trace_chain(t,data,low,chain,slots) { return false; }
    for at in slots {
        if !binary::range_ok(data,at,8) { return false; }
        let old = binary::u64le(data,at);
        let ptr = evacuate(t,e,old);
        if ptr == 0 && old != 0 { return false; }
        if ptr != old {
            e.payloads.push(low+(at as u64));
            e.updates.push(ptr);
        }
    }
    return true;
}

fn trace_parked(t: NativeTrace&, e: Evacuation&, frames: const u8[:], base: u64, stack: Fiber) -> bool {
    // Word zero of a suspension payload is the mapped return slot.
    var word: u8[8] = [0;8];
    if stack.payload < stack.saved || stack.payload >= stack.top || stack.top-stack.payload < 8 ||
        native_store_sync_page(word,stack.payload as i64,0) != 0 { return false; }
    let sp = binary::u64le(word,0);
    return sp != 0 && trace_fiber(t,e,frames,base,stack,sp);
}

fn trace_bound(t: NativeTrace&, e: Evacuation&, fs: FiberStore&, h: FiberHandle) -> bool {
    if h.bound.start == h.bound.end { return true; }
    if h.sig < 0 || h.sig >= fs.types.len { return false; }
    let span = fs.types[h.sig].refs;
    for off in fs.offsets[span.start..span.end] {
        let at = h.bound.start+(off as i64);
        if at >= h.bound.end { break; }
        let old = binary::u64le(fs.bound,at);
        let ptr = evacuate(t,e,old);
        if ptr == 0 && old != 0 { return false; }
        if ptr != old {
            e.bound_slots.push(at);
            e.bound_values.push(ptr);
        }
    }
    return true;
}

enum CollectionSite {
    Allocation,
    Fuel,
    Callback,
    Idle,
}

fn write_weak_pair(e: Evacuation&, at: i64, pair: u64) -> bool {
    if e.scratch == 0 { put64(e.live,at,pair); return true; }
    put64(e.chunk,0,pair);
    return native_store_sync_page(e.chunk[..8],(e.scratch as i64)+at,1) == 0;
}

fn trace_conditional(t: NativeTrace&, e: Evacuation&) -> bool {
    let entries = t.weak;
    if entries {
        while e.ready.len > 0 {
            let slot = e.ready.pop();
            var ptr: u64 = 0;
            var value: u64 = 0;
            if slot < entries.len {
                let edge = entries[slot];
                ptr = if relocated(e,edge.owner) == 0 { edge.owner } else { edge.key };
                value = edge.value;
            } else {
                let index = (slot as i64)-entries.len;
                let offset = e.pairs[index];
                let pair = staged_word(e,offset,true);
                let cage = e.base&0xfffffffe00000000;
                var key = pair&0xffffffff;
                var word = pair>>32;
                // Null never activates a pair. An immediate i31 key
                // stays live without a forwarding entry.
                if key == 0 { continue; }
                if (key&1) == 0 {
                    ptr = cage+(key<<1);
                    let moved = relocated(e,ptr);
                    if moved != 0 { key = (moved>>1)&0xffffffff; ptr = 0; }
                }
                if ptr == 0 {
                    if word != 0 && (word&1) == 0 {
                        let moved = evacuate(t,e,cage+(word<<1));
                        if moved == 0 { return false; }
                        word = (moved>>1)&0xffffffff;
                    }
                    if !write_weak_pair(e,offset,key|(word<<32)) { return false; }
                    e.pairs[index] = 0;
                    continue;
                }
            }
            if ptr < e.base || ptr >= e.limit || (ptr&7) != 0 { return false; }
            let at = (ptr-e.base)>>3;
            let head = moved_slot(e,at as i64);
            if head == 0 || head >= GC_WAIT {
                e.waiting[slot] = head;
                set_moved_slot(e,at as i64,GC_WAIT+slot);
            } else if value == 0 || evacuate(t,e,value) == 0 { return false; }
        }
    }
    return true;
}

fn publish_weak(t: NativeTrace&, e: const Evacuation&) {
    var entries = t.weak;
    if entries {
        for edge,i in entries {
            if edge.id == 0 { continue; }
            let owner = relocated(e,edge.owner);
            if edge.key == 0 {
                if owner == 0 { entries[i] = NativeWeakEdge {}; }
                else { entries[i].owner = owner; }
                continue;
            }
            let key = relocated(e,edge.key);
            if owner == 0 || key == 0 { entries[i] = NativeWeakEdge {}; }
            else { entries[i] = NativeWeakEdge { edge.id,owner,key,relocated(e,edge.value) }; }
        }
    }
}

fn trace_roots(t: NativeTrace&, frames: const u8[:], begin: i64, e: Evacuation&, fs: FiberStore&, site: CollectionSite) -> bool {
    let weak = t.weak;
    if weak {
        for edge in weak {
            if edge.id != 0 && edge.key == 0 { let _ = e.registered.insert(edge.owner,true); }
        }
    }
    let base = binary::u64le(frames,begin+CTX+144)-(begin as u64);
    if e.sweep {
        for h in fs.handles { e.keys.push(h.key); }
        e.marked.resize(fs.handles.len,false);
    } else {
        // Only the active stack has up-to-date saves in the Store header.
        let active = fiber_park(frames[begin..]);
        let pc = if site == CollectionSite.Callback { 0 } else { binary::u64le(frames,begin+272) };
        if !trace_fiber(t,e,frames,base,active,pc) { return false; }
        for stack in fs.stacks {
            if stack.floor != 0 && stack.top != active.top && !trace_parked(t,e,frames,base,stack) { return false; }
        }
        for h in fs.handles {
            if h.key != 0 && !trace_bound(t,e,fs,h) { return false; }
        }
    }
    for old in t.pins {
        let ptr = evacuate(t,e,old);
        if ptr == 0 && old != 0 { return false; }
        e.pins.push(ptr);
    }
    for img in t.images {
        let f = img.state;
        let head = binary::u64le(frames,f+464);
        if head != 0 && !trace_exceptions(t,e,head) { return false; }
        if e.sweep { continue; }
        if f != begin && !trace_chain(t,frames,base,binary::u64le(frames,f+72),e.slots) { return false; }
        let init = binary::u64le(frames,f+80);
        let count = binary::u64le(frames,f+88);
        if count != 0 {
            if init < base || init-base > (frames.len as u64) || count > ((frames.len as u64)-(init-base))/8 { return false; }
            for i in count as i64 { e.slots.push(((init-base) as i64)+8*i); }
        }
    }
    for r in t.roots {
        if r.dropped >= 0 && frames[r.dropped] != 0 { continue; }
        let n = if r.table { binary::u32le(frames,r.at-16) as i64 } else { r.count };
        if n > r.count || !binary::range_ok(frames,r.at,8*n) { return false; }
        for i in n {
            let at = r.at+8*i;
            let value = binary::u64le(frames,at);
            if e.sweep { trace_handle(e,value); }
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
    let entries = t.weak;
    if entries {
        e.waiting.resize(entries.len,0);
        for j in entries.len {
            let i = entries.len-1-j;
            if entries[i].value != 0 { e.ready.push(i as u32); }
        }
    }
    // A continuation can reference a managed object and vice versa.
    // Drain both queues to a fixed point before releasing any mapping.
    var scan: i64 = 0;
    var index: i64 = 0;
    while true {
        if !trace_objects(t,e,scan) { return false; }
        if e.ready.len != 0 {
            if !trace_conditional(t,e) { return false; }
            continue;
        }
        if index == e.work.len { break; }
        let h = fs.handles[e.work[index]];
        index += 1;
        if !trace_bound(t,e,fs,h) { return false; }
        var id = h.inner;
        while id >= 0 {
            if !trace_parked(t,e,frames,base,fs.stacks[id]) { return false; }
            if id == h.outer { break; }
            id = fs.stacks[id].parent;
        }
    }
    // No more strong edges can appear. Clear unresolved pairs in
    // the staged image only, preserving rollback on allocation failure.
    for offset in e.pairs {
        if offset != 0 && !write_weak_pair(e,offset,0) { return false; }
    }
    return true;
}

// ABI 5 reserves a 3 GiB old space and leaves its first page unused.
let GC_HEAP_BYTES: i64 = 3221221376;

// ABI 5 records the compression base, the reserved span relative to
// that base and the hard cap. The bump limit can grow independently.
fn gc_base(window: u64, span: u64, cap: u64) -> u64 {
    return window+span-cap;
}

fn gc_capacity(current: u64, required: u64, cap: u64) -> u64 {
    if required <= current { return current; }
    let grown = if required > current*2 { (required+4095)&0xfffffffffffff000 } else { current*2 };
    return if grown < cap { grown } else { cap };
}

fn collect_native(t: NativeTrace&, frames: u8[:], begin: i64, fs: FiberStore&,
    site: CollectionSite = CollectionSite.Allocation, host_request: u64 = 0) -> u64 {
    var e = Evacuation {};
    return compact_native(t,frames,begin,fs,site,e,host_request);
}

fn compact_native(t: NativeTrace&, frames: u8[:], begin: i64, fs: FiberStore&,
    site: CollectionSite, e: Evacuation&, host_request: u64 = 0) -> u64 {
    let limit = binary::u64le(frames,begin+8);
    let cursor = binary::u64le(frames,begin);
    let requested = if site == CollectionSite.Allocation { binary::u64le(frames,begin+264) } else { host_request };
    let cap = binary::u64le(frames,begin+48);
    if cap == 0 && (site != CollectionSite.Idle || limit != 0) { return 12; }
    if cap > (GC_HEAP_BYTES as u64) || requested > cap { return 12; }
    let base = gc_base(binary::u64le(frames,begin+16),binary::u64le(frames,begin+24),cap);
    if limit < base || limit-base > cap { return 12; }
    if cursor < base || cursor > limit || (cursor&7) != 0 { return 12; }
    e.base = base;
    e.limit = cursor;
    e.sweep = site == CollectionSite.Idle;
    let used = (cursor-base) as i64;
    if used <= 67108864 {
        e.moved.resize(used/8,0);
        return stage_collection(t,frames,begin,fs,site,e,requested,cap,limit);
    }
    e.chunk.resize(65536,0);
    let bytes = used+used/2;
    let addr = native_store_heap(bytes);
    if addr <= 0 { return 12; }
    e.scratch = addr as u64;
    e.forwarding = (addr+used) as u64;
    let status = stage_collection(t,frames,begin,fs,site,e,requested,cap,limit);
    let _ = native_store_release(addr,bytes);
    e.scratch = 0;
    e.forwarding = 0;
    return status;
}

fn stage_collection(t: NativeTrace&, frames: u8[:], begin: i64, fs: FiberStore&, site: CollectionSite,
    e: Evacuation&, requested: u64, cap: u64, limit: u64) -> u64 {
    if !trace_roots(t,frames,begin,e,fs,site) { return 12; }
    let base = e.base;
    let next = base+(e.live_len as u64);
    let needed = (e.live_len as u64)+requested;
    if needed > cap { return 12; }
    if e.scratch == 0 {
        if !heap_copy(e.live,base,1) { return 12; }
    } else if !copy_heap_range(e.chunk,base,e.scratch,e.live_len) { return 12; }
    put64(frames,begin+8,base+gc_capacity(limit-base,needed,cap));
    publish_weak(t,e);
    for value,i in e.pins { t.pins[i] = value; }
    for at,i in e.bound_slots { put64(fs.bound,at,e.bound_values[i]); }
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
