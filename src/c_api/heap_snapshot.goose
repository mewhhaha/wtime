namespace wcapi;

import std;
import binary;
import types.types;
import decode.module;
import validate.subtype;
import wasi.store_cont;
import wasi.store_machine;
import wasi.store_collect;
import aot.store_metadata;
import aot.store_layout;
import aot.store_elf;
import c_api.native;
import c_api.function_snapshot;

// V3 stores full roots relative to a source address, and compressed
// fields relative to a cage with 64 bytes reserved before the first
// object. Use a logical base so the wire never needs our actual address.
let WIRE_BASE: u64 = 0x200000040;
let BAD_OBJECT = "StoreSnapshot invalid canonical GC object header";
let BAD_CARDS = "StoreSnapshot GC card index does not match object layout";
let BAD_REFERENCE = "StoreSnapshot reference type mismatch";
let HEAP_UNSUPPORTED = "unsupported StoreSnapshot resources";

root struct HeapImage {
    src: u64 = 0,
    dst: u64 = 0,
    live: u8[>..] = [],
    moved: u32[>..] = [],
    cards: u16[>..] = [],
    // Module type index + 1 at each aligned object start. A zero
    // entry marks an interior address and cannot be a reference.
    objects: u32[>..] = [],
    functions: FunctionSlot[>..] = [],
    handles: u64[>..] = [],
    expected: wtype::RefType[>..] = [],
}

fn managed_type(m: const wdec::Module&, ty: wtype::RefType) -> bool {
    return !waot::store_cont_ref(m,ty.heap) && !waot::store_function_ref(m,ty.heap) &&
        !waot::store_exception_ref(ty.heap.kind);
}

fn relocate_object(h: const HeapImage&, m: const wdec::Module&, ty: wtype::RefType, off: u64) -> u64 {
    if (off&7) != 0 || off >= h.live.len { return 0; }
    let idx = h.objects[off>>3];
    if idx == 0 || !wval::heap_matches(m,wtype::heap_exact(idx-1),ty.heap) { return 0; }
    return h.dst+off;
}

fn heap_word(h: const HeapImage&, m: const wdec::Module&, ty: wtype::RefType, word: u64) -> u64 {
    if word < h.src { return 0; }
    var off = word-h.src;
    if h.moved.len != 0 {
        if (off&7) != 0 || off/8 >= h.moved.len || h.moved[off/8] == 0 { return 0; }
        off = ((h.moved[off/8] as u64)-1)<<3;
    }
    return relocate_object(h,m,ty,off);
}

fn valid_i31(m: const wdec::Module&, ty: wtype::RefType, word: u64) -> bool {
    if ty.heap.kind == wtype::HeapKind.Extern { return (word>>32) == 0x57544933 && (word&1) != 0; }
    return (word&1) != 0 && word <= 0xffffffff &&
        wval::heap_matches(m,wtype::heap_abstract(wtype::HeapKind.I31),ty.heap);
}

fn relocate_field(h: HeapImage&, m: const wdec::Module&, pos: i64, ty: wtype::RefType, capture: bool) -> bool {
    let raw = binary::u32le(h.live,pos);
    if raw == 0 { return ty.nullable; }
    if (raw&3) != 0 { return valid_i31(m,ty,raw); }
    let base = if capture { h.src&0x1ffffffff } else { 64 };
    let address = (raw as u64)<<1;
    if address < base { return false; }
    let relocated = relocate_object(h,m,ty,address-base);
    if relocated == 0 { return false; }
    wwasi::put32(h.live,pos,(relocated>>1) as! u32);
    return true;
}

// First index every object boundary and canonical type. A separate walk
// validates references so forward edges and cycles work in either direction.
fn walk_heap(h: HeapImage&, trace: wwasi::NativeTrace&, m: const wdec::Module&,
    meta: const waot::StoreMeta&, types: const u8[:], capture: bool) -> const u8[:] {
    var ids: u32[>..] = [];
    ids.resize(meta.canon_count,0);
    for id,i in meta.canon {
        let wire = if capture { id } else { binary::u32le(types,4*(id as i64)) };
        if wire >= ids.len {
            if wire > 1048576 { return HEAP_UNSUPPORTED; }
            ids.resize((wire as i64)+1,0);
        }
        let prev = ids[wire];
        if prev != 0 && meta.canon[prev-1] != id { return BAD_OBJECT; }
        ids[wire] = (i+1) as u32;
    }
    var starts: i64[>..] = [];
    h.objects.resize(h.live.len/8,0);
    var at: i64 = 0;
    while at < h.live.len {
        let header = binary::u32le(h.live,at);
        let len = binary::u32le(h.live,at+4);
        let id = header>>3;
        let kind = header&7;
        if id >= ids.len || ids[id] == 0 || (kind != 0 && kind != 2) || (kind == 0 && len != 0) { return BAD_OBJECT; }
        let idx = ids[id]-1;
        let local = (meta.canon[idx]<<3)|kind;
        let n = wwasi::heap_size(trace,local,len);
        if n < 8 || n > h.live.len-at { return BAD_OBJECT; }
        wwasi::put32(h.live,at,local);
        starts.push(at);
        h.objects[at/8] = idx+1;
        let card = (at+64)/512;
        if card >= h.cards.len {
            h.cards.resize(card+1,0xffff);
            h.cards[card] = ((at+64)%512) as u16;
        }
        at += n;
    }
    for start in starts {
        let ty = m.subtypes[h.objects[start/8]-1];
        let array = ty.comp_kind == wtype::CompositeKind.Array;
        var pos: u32 = 8;
        if ty.has_descriptor {
            let desc = wtype::RefType { false,wtype::heap_defined(ty.descriptor) };
            if !relocate_field(h,m,start+8,desc,capture) { return BAD_REFERENCE; }
            pos += 4;
        }
        if array && (m.fields[ty.start1].storage.kind != wtype::StorageKind.Val ||
            m.fields[ty.start1].storage.val_type.kind != wtype::ValKind.Ref) { continue; }
        let count = if array { binary::u32le(h.live,start+4) as i64 } else { ty.len1 };
        for j in count {
            let storage = m.fields[ty.start1+(if array { 0 } else { j })].storage;
            let width = waot::gc_width(m,storage) as u32;
            pos = waot::gc_field_offset(pos,width);
            let off = start+(pos as i64);
            pos += width;
            if storage.kind != wtype::StorageKind.Val || storage.val_type.kind != wtype::ValKind.Ref { continue; }
            let expected = storage.val_type.ref_type;
            if width == 4 {
                if !relocate_field(h,m,off,expected,capture) { return BAD_REFERENCE; }
            } else if waot::store_function_ref(m,expected.heap) {
                h.functions.push(FunctionSlot { off as u32,expected });
            } else {
                let key = binary::u64le(h.live,off);
                if key == 0 && expected.nullable { continue; }
                if !waot::store_cont_ref(m,expected.heap) { return HEAP_UNSUPPORTED; }
                h.handles.push(key);
                h.expected.push(expected);
            }
        }
    }
    return "";
}

// During capture the collector works on the private scheduler image and
// a copy of the root slots. Leave the live heap and native frame alone.
fn stage_heap(h: HeapImage&, fs: wwasi::FiberStore&, m: const wdec::Module&,
    meta: const waot::StoreMeta&, code: const waot::StoreCode&, frame: u64,
    types: const u8[:], capture: bool) -> const u8[:] {
    let bounds = wwasi::native_bounds(m,meta);
    var layouts: wwasi::HeapLayout[>..] = [];
    var tags: wwasi::HeapLayout[>..] = [];
    var fields: u32[>..] = [];
    var roots: wwasi::RootRange[>..] = [];
    var images: wwasi::TraceImage[>..] = [];
    var maps: u8[>..] = [];
    var pins: u64[>..] = [];
    var trace = wwasi::NativeTrace { layouts,tags,fields,roots,images,maps,pins,null,null };
    wwasi::trace_register(trace,m,meta,code,meta.canon,0,bounds.tables,bounds.elements);
    let base = wwasi::gc_base(load(frame+16),load(frame+24),load(frame+48));
    if capture {
        var mirror: u8[>..] = [];
        mirror.resize(bounds.elements+(meta.elem_bytes as i64),0);
        copy_in(frame,mirror);
        var e = wwasi::Evacuation {};
        e.base = base;
        e.limit = load(frame);
        if e.limit < base || e.limit > load(frame+8) || (e.limit&7) != 0 { return BAD_OBJECT; }
        e.moved.resize(((e.limit-base)/8) as i64,0);
        e.sweep = true;
        if !wwasi::trace_roots(trace,mirror,0,e,fs,wwasi::CollectionSite.Idle) { return BAD_OBJECT; }
        // Map original full-width roots in globals, tables and bound
        // words once. Compressed fields in e.live already use new offsets.
        h.moved.append(e.moved);
        h.src = base;
        h.dst = WIRE_BASE;
        h.live.append(e.live);
    } else { h.dst = base; }
    return walk_heap(h,trace,m,meta,types,capture);
}

fn relocate_globals(h: const HeapImage&, m: const wdec::Module&, meta: const waot::StoreMeta&, incoming: u8[:],
    offsets: u8[>..]&) -> const u8[:] {
    for g,i in m.globals {
        if g.ty.value.kind != wtype::ValKind.Ref { continue; }
        let ty = g.ty.value.ref_type;
        if !managed_type(m,ty) { continue; }
        let off = meta.global_offsets[i];
        if off == 0xffffffff { continue; }
        let at = (off as i64)-256;
        if !binary::range_ok(incoming,at,8) { return BAD_REFERENCE; }
        let word = binary::u64le(incoming,at);
        if (word == 0 && ty.nullable) || valid_i31(m,ty,word) { continue; }
        let ptr = heap_word(h,m,ty,word);
        if ptr == 0 { return BAD_REFERENCE; }
        wwasi::put64(incoming,at,ptr);
        binary::write_u32le(offsets,off);
    }
    return "";
}
