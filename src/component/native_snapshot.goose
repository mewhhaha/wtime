namespace wcomp;

import std;
import types.error;
import types.types;
import runtime.store;
import runtime.digest;
import decode.module;
import aot.store_metadata;
import aot.store_elf;
import wasi.store_machine;
import component.linker;
import component.error;
import component.native;

// A trusted, reusable local image. Keep the scalar payload and drop bits,
// never the ABI header with addresses into the source Store and module.
root struct NativeSnapshot {
    fingerprint: u8[>..] = [],
    context: u8[>..] = [],
    lengths: u64[>..] = [],
    bytes: u8[>..] = [],
}

let SNAPSHOT_HEADER: i64 = 256;
let PREPARED_MISMATCH = "snapshot requires a fresh Store and matching prepared modules";

fn snapshot_supported(m: const wdec::Module&, meta: const waot::StoreMeta&) -> bool {
    if m.imported_funcs != m.imports.len || meta.gc || meta.continuations ||
        meta.elem_bytes != 0 || m.tables.len != 0 || m.tags.len != 0 ||
        meta.ctx_bytes < SNAPSHOT_HEADER || meta.memory_max.len != m.memories.len { return false; }
    for g,i in m.globals {
        if g.ty.value.kind == wtype::ValKind.Ref || meta.global_offsets[i] < SNAPSHOT_HEADER { return false; }
    }
    for mt in m.memories { if mt.shared { return false; } }
    return true;
}

fn capture_native_snapshot(s: const wrt::Store&, inst: const ComponentInstance&, snap: NativeSnapshot&) -> ComponentError {
    if snap.fingerprint.len != 0 || snap.context.len != 0 || snap.lengths.len != 0 || snap.bytes.len != 0 {
        return link_error("snapshot output must be empty");
    }
    if inst.native_modules.len != 1 || inst.native_layouts.len != 1 || !inst.native_layouts[0].ready ||
        inst.native_busy[0] || inst.native_active >= 0 || s.instances.len != 0 {
        return link_error("snapshot requires one idle native instance");
    }
    let entry = inst.native_modules[0];
    let desc = inst.native_data[entry.start..entry.start+96];
    let raw = inst.native_data[entry.start+96..entry.start+96+entry.length];
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !waot::store_descriptor(raw,entry.elf,entry.base as u64,desc,m,meta,code) ||
        !snapshot_supported(m,meta) || s.mems.len != m.memories.len {
        return link_error("unsupported native snapshot resources");
    }
    for mem,i in s.mems {
        let err = wrt::mem_read_slice(s,i as u32,0,mem.byte_len,snap.bytes);
        if !wtype::err_is_ok(err) { return runtime_error(err); }
        snap.lengths.push(mem.byte_len);
    }
    let context = inst.native_offsets[0]+wwasi::CTX;
    snap.context.append(inst.native_frames[context+SNAPSHOT_HEADER..context+(meta.ctx_bytes as i64)]);
    wrt::sha256(raw,snap.fingerprint);
    return ComponentError {};
}

fn instantiate_native_prepared(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    group: i64, snap: const NativeSnapshot&) -> ComponentError {
    if inst.native_modules.len != 1 || inst.native_layouts.len != 0 || s.instances.len != 0 ||
        s.mems.len != 0 || snap.fingerprint.len != 32 { return link_error(PREPARED_MISMATCH); }
    var minima: u64[>..] = [];
    fn prepare(raw: const u8[:], m: wdec::Module&, meta: const waot::StoreMeta&) -> ComponentError {
        var digest: u8[>..] = [];
        wrt::sha256(raw,digest);
        if digest[..] != snap.fingerprint[..] || !snapshot_supported(m,meta) ||
            snap.context.len != (meta.ctx_bytes as i64)-SNAPSHOT_HEADER ||
            snap.lengths.len != m.memories.len { return link_error(PREPARED_MISMATCH); }
        // Reserve the saved extent in the normal allocator so Store and
        // per-memory budgets are checked before any mapping is published.
        var left = snap.bytes.len as u64;
        for mt,i in m.memories {
            let size = snap.lengths[i];
            let pages = size>>mt.page_size_log2;
            if size > left || (pages<<mt.page_size_log2) != size ||
                pages < mt.limits.min || pages > meta.memory_max[i] { return link_error(PREPARED_MISMATCH); }
            left -= size;
            minima.push(mt.limits.min);
            m.memories[i].limits.min = pages;
        }
        if left != 0 { return link_error(PREPARED_MISMATCH); }
        return ComponentError {};
    }
    fn restore(m: const wdec::Module&, meta: const waot::StoreMeta&, code: const waot::StoreCode&,
        index: i64, pos: i64, bounds: wwasi::FrameBounds) -> ComponentError {
        var at: i64 = 0;
        for n,i in snap.lengths {
            s.mems[i].ty.limits.min = minima[i];
            let end = at+(n as i64);
            let err = wrt::mem_write_slice(s,i as u32,0,snap.bytes[at..end]);
            if !wtype::err_is_ok(err) { return runtime_error(err); }
            at = end;
        }
        if !wwasi::sync_memories(s,inst.native_memories,1) { return link_error("native memory restore failed"); }
        for b,i in snap.context { inst.native_frames[pos+wwasi::CTX+SNAPSHOT_HEADER+i] = b; }
        return ComponentError {};
    }
    return bind_native_with(eng,s,inst,0,group,prepare,restore);
}
