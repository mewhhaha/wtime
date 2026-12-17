namespace wcapi;

import std;
import binary;
import types.types;
import decode.module;
import validate.subtype;
import wasi.store_machine;
import aot.store_metadata;
import aot.store_layout;
import c_api.native;

struct FunctionSlot {
    offset: u32,
    expected: wtype::RefType,
}

let FUNCTION_MISMATCH = "StoreSnapshot reference type mismatch";
let FUNCTION_OFFSET = "StoreSnapshot invalid relocation or page offset";

// A host target takes five bytes, a definition takes nine. Validate the
// count, tag and offset order before reading the destination's metadata.
fn function_end(data: const u8[:], at: i64) -> i64 {
    if !binary::range_ok(data,at,5) { return -1; }
    if data[at] == 1 { return at+5; }
    if data[at] == 0 && binary::range_ok(data,at,9) { return at+9; }
    return -1;
}

fn index_functions(data: const u8[:], at: i64, first: i64, end: i64) -> i64 {
    if !binary::range_ok(data,at,4) { return -1; }
    let count = binary::u32le(data,at);
    var pos = at+4;
    var prev = first-1;
    for i in count {
        if !binary::range_ok(data,pos,4) { return -1; }
        let offset = binary::u32le(data,pos) as i64;
        if offset <= prev || (offset&7) != 0 || offset+8 > end { return -1; }
        prev = offset;
        pos = function_end(data,pos+4);
        if pos < 0 { return -1; }
    }
    return pos;
}

fn target_index(ctx: u64, n: i64, record: u64) -> i64 {
    if n == 0 { return -1; }
    let records = load(ctx+160);
    let first = load(records);
    if record < first || (record-first)%24 != 0 { return -1; }
    let i = (record-first)/24;
    if i >= (n as u64) || load(records+8*i) != record { return -1; }
    return i as i64;
}

fn write_target(out: u8[>..]&, owner: u32, idx: u32) {
    out.push(0);
    binary::write_u32le(out,owner);
    binary::write_u32le(out,idx);
}

// The native reference vector includes imported functions first. V3
// numbers definitions from zero separately from the host callback list.
fn encode_function(out: u8[>..]&, owner: u32, imports: u32, index: u32) {
    if index < imports {
        out.push(1);
        binary::write_u32le(out,index);
    } else { write_target(out,owner,index-imports); }
}

fn resolve_function(m: const wdec::Module&, meta: const waot::StoreMeta&, ctx: u64,
    owner: u32, data: const u8[:], pos: i64, expected: wtype::RefType) -> u64 {
    var idx = binary::u32le(data,pos+1) as i64;
    if data[pos] == 1 {
        if idx >= m.imported_funcs { return 0; }
    } else {
        if idx != owner { return 0; }
        idx = m.imported_funcs+(binary::u32le(data,pos+5) as i64);
    }
    if idx >= meta.func_types.len ||
        !wval::heap_matches(m,wtype::heap_exact(meta.func_types[idx]),expected.heap) { return 0; }
    return load(load(ctx+160)+8*(idx as u64));
}

fn function_globals(m: const wdec::Module&, meta: const waot::StoreMeta&, slots: FunctionSlot[>..]&) {
    for g,i in m.globals {
        if g.ty.value.kind != wtype::ValKind.Ref || !waot::store_function_ref(m,g.ty.value.ref_type.heap) { continue; }
        let off = meta.global_offsets[i];
        if off != 0xffffffff { slots.push(FunctionSlot { off,g.ty.value.ref_type }); }
    }
}

// Do not export native addresses. A Rust image may leave a source word
// in the patched slot. Ignore it and resolve the target in this Store.
fn capture_functions(m: const wdec::Module&, meta: const waot::StoreMeta&, ctx: u64, owner: u32,
    bytes: u8[:], base: i64, slots: const FunctionSlot[:], out: u8[>..]&) -> bool {
    let count = out.len;
    binary::write_u32le(out,0);
    var n: u32 = 0;
    for slot in slots {
        let at = (slot.offset as i64)-base;
        if !binary::range_ok(bytes,at,8) { return false; }
        let record = binary::u64le(bytes,at);
        if record == 0 && slot.expected.nullable { continue; }
        let idx = target_index(ctx,meta.func_types.len,record);
        if idx < 0 { return false; }
        wwasi::put64(bytes,at,0);
        binary::write_u32le(out,slot.offset);
        encode_function(out,owner,m.imported_funcs as u32,idx as u32);
        n += 1;
    }
    wwasi::put32(out,count,n);
    return true;
}

fn restore_functions(m: const wdec::Module&, meta: const waot::StoreMeta&, ctx: u64, owner: u32,
    bytes: u8[:], base: i64, slots: const FunctionSlot[:], data: const u8[:], patches: i64) -> bool {
    var count = binary::u32le(data,patches);
    var pos = patches+4;
    for slot in slots {
        let at = (slot.offset as i64)-base;
        if !binary::range_ok(bytes,at,8) { return false; }
        if count == 0 || binary::u32le(data,pos) != slot.offset {
            if !slot.expected.nullable || binary::u64le(bytes,at) != 0 { return false; }
            continue;
        }
        let record = resolve_function(m,meta,ctx,owner,data,pos+4,slot.expected);
        if record == 0 { return false; }
        wwasi::put64(bytes,at,record);
        pos = function_end(data,pos+4);
        count -= 1;
    }
    return count == 0;
}
