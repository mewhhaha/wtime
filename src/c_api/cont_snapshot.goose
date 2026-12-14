namespace wcapi;

import std;
import binary;
import types.types;
import decode.module;
import validate.subtype;
import wasi.store_cont;
import aot.store_metadata;
import aot.store_layout;
import c_api.native;
import c_api.fibers;
import c_api.heap_snapshot;

// WTSN0001 V3 stores arena slots and their LIFO free list. The wire
// contains function targets, never StoreFuncRef addresses. Keep offsets
// into the owning snapshot until the destination module is available.
struct ContSlot {
    generation: u32,
    cid: u32,
    start: i64 = -1,
    bound: wtype::Span = wtype::Span {},
    managed: wtype::Span = wtype::Span {},
    patches: wtype::Span = wtype::Span {},
}

let CONT_LAYOUT = "StoreSnapshot invalid wire layout";
let CONT_EOF = "StoreSnapshot unexpected EOF";
let CONT_UNSUPPORTED = "unsupported StoreSnapshot resources";
let CONT_MISMATCH = "StoreSnapshot reference type mismatch";

fn index_continuations(data: const u8[:], at: i64, slots: ContSlot[>..]&, free: u32[>..]&) -> const u8[:] {
    if !binary::range_ok(data,at,8) { return CONT_EOF; }
    let count = binary::u32le(data,at);
    var pos = at+4;
    if count > (data.len-pos-4)/9 { return CONT_EOF; }
    for i in count {
        if !binary::range_ok(data,pos,9) { return CONT_EOF; }
        var slot = ContSlot { generation: binary::u32le(data,pos),cid: binary::u32le(data,pos+4), .. };
        let tag = data[pos+8];
        if slot.generation == 0 || tag > 1 { return CONT_LAYOUT; }
        pos += 9;
        if tag != 0 {
            if !binary::range_ok(data,pos,21) { return CONT_EOF; }
            if binary::u32le(data,pos) != slot.cid { return CONT_LAYOUT; }
            if data[pos+4] != 0 { return CONT_UNSUPPORTED; } // host function
            slot.start = pos;
            let words = binary::u32le(data,pos+17) as i64;
            pos += 21;
            slot.bound = wtype::Span { pos,pos+8*words };
            pos = slot.bound.end;
            if !binary::range_ok(data,pos,8) { return CONT_EOF; }
            let num = binary::u32le(data,pos) as i64;
            pos += 4;
            if !binary::range_ok(data,pos,4*num+4) { return CONT_EOF; }
            slot.managed = wtype::Span { pos,pos+4*num };
            var last: i64 = -1;
            for j in num {
                let idx = binary::u32le(data,pos) as i64;
                if idx <= last || idx >= words { return "StoreSnapshot invalid relocation or page offset"; }
                last = idx;
                pos += 4;
            }
            let patches = binary::u32le(data,pos) as i64;
            pos += 4;
            slot.patches = wtype::Span { pos,pos+13*patches };
            if !binary::range_ok(data,pos,13*patches) { return CONT_EOF; }
            var prev: i64 = -1;
            for j in patches {
                let idx = binary::u32le(data,pos) as i64;
                if idx <= prev || idx >= words { return "StoreSnapshot invalid relocation or page offset"; }
                if data[pos+4] != 0 { return CONT_UNSUPPORTED; }
                prev = idx;
                pos += 13;
            }
        }
        slots.push(slot);
    }
    if !binary::range_ok(data,pos,4) { return CONT_EOF; }
    let n = binary::u32le(data,pos) as i64;
    pos += 4;
    if !binary::range_ok(data,pos,4*n) { return CONT_EOF; }
    if pos+4*n != data.len { return "StoreSnapshot has unexpected trailing bytes"; }
    var seen: bool[>..] = [];
    seen.resize(count,false);
    for i in n {
        let idx = binary::u32le(data,pos+4*i);
        if idx >= count || seen[idx] || slots[idx].start >= 0 || slots[idx].generation == 0xffffffff {
            return "StoreSnapshot invalid free slot";
        }
        seen[idx] = true;
        free.push(idx);
    }
    return "";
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

fn mark_bound(fs: const wwasi::FiberStore&, key: u64, seen: bool[:], work: i64[>..]&) -> bool {
    let i = (key&0xffffffff) as i64 - 1;
    let gen = key>>32;
    if gen == 0 || i < 0 || i >= fs.handles.len || gen > fs.handles[i].generation { return false; }
    if !seen[i] && fs.handles[i].key == key { seen[i] = true; work.push(i); }
    return true;
}

fn capture_continuations(fs: wwasi::FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    ctx: u64, owner: u32, type_base: u32, heap: const HeapImage&, roots: const u64[:], out: u8[>..]&) -> const u8[:] {
    var seen: bool[>..] = [];
    seen.resize(fs.handles.len,false);
    var work: i64[>..] = [];
    for key in roots {
        if !mark_bound(fs,key,seen,work) { return CONT_LAYOUT; }
    }
    var present = roots.len != 0;
    for g,i in m.globals {
        if g.ty.value.kind != wtype::ValKind.Ref || managed_type(m,g.ty.value.ref_type) { continue; }
        let off = meta.global_offsets[i] as u64;
        if off == 0xffffffff { continue; }
        if off < 256 || off+8 > meta.ctx_bytes { return CONT_UNSUPPORTED; }
        let key = load(ctx+off);
        if key == 0 { continue; }
        if !waot::store_cont_ref(m,g.ty.value.ref_type.heap) || !mark_bound(fs,key,seen,work) { return CONT_UNSUPPORTED; }
        present = true;
    }
    if !present { return ""; }
    if out.len != 0 { return CONT_UNSUPPORTED; }
    // Only reachable starts survive capture. A start can bind another
    // continuation even when the latter has no reference in a global.
    var cursor: i64 = 0;
    while cursor < work.len {
        let h = fs.handles[work[cursor]];
        cursor += 1;
        let def = target_index(ctx,meta.func_types.len,h.func);
        if def < 0 { return CONT_UNSUPPORTED; }
        let ty = m.subtypes[meta.func_types[def]];
        var at = h.bound.start;
        for j in ty.start1..ty.start1+ty.len1 {
            if at == h.bound.end { break; }
            let v = m.val_types[j];
            if v.kind == wtype::ValKind.Ref {
                let word = binary::u64le(fs.bound,at);
                if word != 0 && waot::store_cont_ref(m,v.ref_type.heap) {
                    if !mark_bound(fs,word,seen,work) { return CONT_LAYOUT; }
                } else if word != 0 && waot::store_exception_ref(v.ref_type.heap.kind) { return CONT_UNSUPPORTED; }
            }
            at += if v.kind == wtype::ValKind.V128 { 16 } else { 8 };
        }
        if at != h.bound.end { return CONT_LAYOUT; }
    }
    binary::write_u32le(out,fs.handles.len as u32);
    var free: u32[>..] = [];
    var head = fs.free_head;
    while head != 0 {
        free.push((head-1) as u32);
        head = fs.handles[(head-1) as i64].next_free;
    }
    for h,i in fs.handles {
        let cid: u32 = if h.residual < 0 { 0xffffffff } else { type_base+meta.canon[fs.types[h.residual].index] };
        binary::write_u32le(out,h.generation);
        binary::write_u32le(out,cid);
        if !seen[i] { out.push(0); continue; }
        out.push(1);
        binary::write_u32le(out,cid);
        let def = target_index(ctx,meta.func_types.len,h.func);
        write_target(out,owner,def as u32);
        binary::write_u32le(out,fs.types[h.sig].results as u32);
        binary::write_u32le(out,((h.bound.end-h.bound.start)/8) as u32);
        let start = out.len;
        out.append(fs.bound[h.bound.start..h.bound.end]);
        let gc = out.len;
        binary::write_u32le(out,0);
        var funcs: u8[>..] = [];
        let ty = m.subtypes[meta.func_types[def]];
        var at = h.bound.start;
        for j in ty.start1..ty.start1+ty.len1 {
            if at == h.bound.end { break; }
            let v = m.val_types[j];
            if v.kind == wtype::ValKind.Ref && waot::store_function_ref(m,v.ref_type.heap) {
                let record = binary::u64le(fs.bound,at);
                if record != 0 {
                    let target = target_index(ctx,meta.func_types.len,record);
                    if target < 0 { return CONT_UNSUPPORTED; }
                    wwasi::put64(out,start+at-h.bound.start,0);
                    binary::write_u32le(funcs,((at-h.bound.start)/8) as u32);
                    write_target(funcs,owner,target as u32);
                }
            } else if v.kind == wtype::ValKind.Ref && managed_type(m,v.ref_type) {
                let word = binary::u64le(fs.bound,at);
                if word != 0 && !valid_i31(m,v.ref_type,word) {
                    let ptr = heap_word(heap,m,v.ref_type,word);
                    if ptr == 0 { return CONT_MISMATCH; }
                    wwasi::put64(out,start+at-h.bound.start,ptr);
                    binary::write_u32le(out,((at-h.bound.start)/8) as u32);
                }
            }
            at += if v.kind == wtype::ValKind.V128 { 16 } else { 8 };
        }
        wwasi::put32(out,gc,((out.len-gc-4)/4) as u32);
        binary::write_u32le(out,(funcs.len/13) as u32);
        out.append(funcs);
    }
    let at = out.len;
    binary::write_u32le(out,0);
    for i in free.len { binary::write_u32le(out,free[free.len-1-i]); }
    for h,i in fs.handles {
        if !seen[i] && h.key != 0 && h.generation != 0xffffffff { binary::write_u32le(out,i as u32); }
    }
    let n = ((out.len-at-4)/4) as u32;
    for j in 4 { out[at+j] = (n>>(8*j)) as! u8; }
    return "";
}

// A stale generation is a valid, permanently consumed reference.
// A future generation must never become live after another allocation.
fn check_cont_word(m: const wdec::Module&, fs: const wwasi::FiberStore&, expected: wtype::RefType, key: u64) -> const u8[:] {
    if key == 0 { return if expected.nullable { "" } else { CONT_MISMATCH }; }
    if !waot::store_cont_ref(m,expected.heap) { return CONT_UNSUPPORTED; }
    let i = (key&0xffffffff) as i64 - 1;
    let gen = key>>32;
    if i < 0 || gen == 0 { return "StoreSnapshot invalid ContRef handle encoding"; }
    if i >= fs.handles.len || gen > fs.handles[i].generation { return "StoreSnapshot ContRef points outside arena"; }
    let h = fs.handles[i];
    if gen == h.generation && h.residual >= 0 &&
        !wval::heap_matches(m,wtype::heap_exact(fs.types[h.residual].index),expected.heap) { return CONT_MISMATCH; }
    return "";
}

fn restore_start(fs: wwasi::FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    ctx: u64, owner: u32, data: const u8[:], heap: const HeapImage&, slot: ContSlot, index: i64) -> const u8[:] {
    let pos = slot.start;
    if binary::u32le(data,pos+5) != owner { return CONT_UNSUPPORTED; }
    let def = binary::u32le(data,pos+9);
    if def >= meta.func_types.len { return CONT_LAYOUT; }
    let records = load(ctx+160);
    let orig = m.subtypes[meta.func_types[def]];
    let sig = fs.handles[index].residual;
    if sig < 0 { return "StoreSnapshot continuation canonical type remap failed"; }
    let rest = m.subtypes[m.subtypes[fs.types[sig].index].cont_func];
    if rest.len1 > orig.len1 || rest.len2 != orig.len2 ||
        binary::u32le(data,pos+13) != wwasi::fiber_words(m,orig.start2,orig.len2) {
        return "StoreSnapshot continuation signature mismatch against target function";
    }
    let n = orig.len1-rest.len1;
    if slot.bound.end-slot.bound.start != 8*wwasi::fiber_words(m,orig.start1,n) {
        return "StoreSnapshot continuation bound_words length mismatch";
    }
    for j in rest.len1 {
        if !wval::val_matches(m,m.val_types[rest.start1+j],m.val_types[orig.start1+n+j]) {
            return "StoreSnapshot continuation remaining parameter subtyping mismatch";
        }
    }
    for j in rest.len2 {
        if !wval::val_matches(m,m.val_types[orig.start2+j],m.val_types[rest.start2+j]) {
            return "StoreSnapshot continuation result subtyping mismatch";
        }
    }

    // The trampoline receives all original arguments, including the
    // stored prefix. Resolve it from this instance's function type.
    var full: i64 = -1;
    for ty,j in fs.types {
        if meta.canon[m.subtypes[ty.index].cont_func] == meta.canon[meta.func_types[def]] { full = j; break; }
    }
    if full < 0 { return CONT_UNSUPPORTED; }
    let start = fs.bound.len;
    fs.bound.append(data[slot.bound.start..slot.bound.end]);
    var at = start;
    var patch = slot.patches.start;
    var gc = slot.managed.start;
    for j in n {
        let v = m.val_types[orig.start1+j];
        if v.kind == wtype::ValKind.Ref {
            let word = binary::u64le(fs.bound,at);
            if patch < slot.patches.end && binary::u32le(data,patch) == (at-start)/8 {
                let func = binary::u32le(data,patch+9);
                if binary::u32le(data,patch+5) != owner || func >= meta.func_types.len ||
                    !waot::store_function_ref(m,v.ref_type.heap) || word != 0 ||
                    !wval::heap_matches(m,wtype::heap_exact(meta.func_types[func]),v.ref_type.heap) { return CONT_MISMATCH; }
                wwasi::put64(fs.bound,at,load(records+8*(func as u64)));
                patch += 13;
            } else if gc < slot.managed.end && binary::u32le(data,gc) == (at-start)/8 {
                let ptr = heap_word(heap,m,v.ref_type,word);
                if ptr == 0 { return CONT_MISMATCH; }
                wwasi::put64(fs.bound,at,ptr);
                gc += 4;
            } else if !valid_i31(m,v.ref_type,word) {
                let err = check_cont_word(m,fs,v.ref_type,word);
                if err.len != 0 { return err; }
            }
        }
        at += if v.kind == wtype::ValKind.V128 { 16 } else { 8 };
    }
    if gc != slot.managed.end || patch != slot.patches.end { return "StoreSnapshot continuation bound relocation does not name a reference slot"; }
    fs.handles[index].sig = full;
    fs.handles[index].func = load(records+8*(def as u64));
    fs.handles[index].bound = wtype::Span { start,at };
    return "";
}

fn restore_continuations(fs: wwasi::FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    ctx: u64, owner: u32, data: const u8[:], types: i64, heap: const HeapImage&,
    slots: const ContSlot[:], free: const u32[:]) -> const u8[:] {
    // All handles must be present before checking references between
    // bound arguments, including references to later arena slots.
    for slot,i in slots {
        var sig: i64 = -1;
        for ty,j in fs.types {
            if binary::u32le(data,types+4*(meta.canon[ty.index] as i64)) == slot.cid { sig = j; break; }
        }
        let key = if slot.start < 0 { 0 } else { ((slot.generation as u64)<<32)|((i+1) as u64) };
        fs.handles.push(wwasi::FiberHandle { key: key,generation: slot.generation,residual: sig, .. });
    }
    for idx in free {
        fs.handles[idx].next_free = fs.free_head;
        fs.free_head = (idx as u64)+1;
    }
    for slot,i in slots {
        if slot.start < 0 { continue; }
        let err = restore_start(fs,m,meta,ctx,owner,data,heap,slot,i);
        if err.len != 0 { return err; }
    }
    return "";
}

fn check_reference_globals(fs: const wwasi::FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    incoming: const u8[:]) -> const u8[:] {
    for g,i in m.globals {
        if g.ty.value.kind != wtype::ValKind.Ref || managed_type(m,g.ty.value.ref_type) { continue; }
        let off = meta.global_offsets[i] as i64;
        if off == 0xffffffff { continue; }
        if !binary::range_ok(incoming,off-256,8) { return CONT_LAYOUT; }
        let err = check_cont_word(m,fs,g.ty.value.ref_type,binary::u64le(incoming,off-256));
        if err.len != 0 { return err; }
    }
    return "";
}
